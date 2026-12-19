# Control-Flow Facts

`ControlFlow<'_>` is a preview SDK view for guard and lifecycle policies.
Requesting it derives the supported `control_flow` capability.

See [policy-queries.md](policy-queries.md) for the shared query-object style,
evidence header, precision/status vocabulary, unknown semantics, and template
starter workflow.

Same-function call-event guard and lifecycle queries use refined call facts and
CFG dominance or post-dominance when those relations are available. MIR
operation order and source spans remain fallback ordering sources when CFG rows
are absent. The API remains preview because interprocedural proof, write-field
events, resource identity pairing, and per-exit cleanup proof are deferred.

In TypeScript and JavaScript a framework can schedule a function to run
later. The call graph includes the possible callback. Its registration
cannot establish that a guard ran before an operation or that cleanup ran
after it. For example, `useEffect(authorize, [])` does not cover a `write()`
on the next line. When the scheduled callback itself is the protected
operation, `guard_outcomes` reports `Unknown`. Set `report_unknown_coverage`
for the same evidence in `missing_guard` or `missing_cleanup`.

Synchronous platform callbacks and forwarded calls preserve call order.
For example, a guard before `rows.map(visit, context)` precedes a synchronous
invocation of `visit`. Its second argument is an index. Comparing it with
`context` would give a false identity proof. When either side of an
`ArgumentBinding` uses modeled arguments, the query reports `Unknown`
for that comparison. This also applies to `call`, `apply`, `Reflect.apply`
and invocations of bound functions recognized by the model. A bound
function can reach its call through a property, array element, argument
or return value. A separate direct call to that function keeps its own
arguments. For `flag ? save : save.bind(null, 0)`, the graph can
identify the same target on both paths. The bound path still prevents
an identity proof. For `flag ? save : save.call.bind(save)`, the second
path uses the first argument as the receiver, so the query also reports
`Unknown`. This distinction also applies to package exports, platform
functions and callbacks returned through `useCallback`. A proof must
hold for every matching invocation at the source site, including separate
closures returned by calls to the same factory. If a method override and
a synchronous callback both match, either can prevent an identity proof.

If a protected target matches both the direct call and a scheduled
callback at one site, `guard_outcomes` and `missing_guard` each count the
site once toward `max_paths`. A refuted guard
on the direct call still yields `Violation`. A guard covering the direct
call alone yields `Unknown` with reason `scheduled_callback`. A callback
that does not match the protected target has no effect on that proof.
`missing_cleanup` applies the same rule to the start of a lifecycle.

JSX components are scheduled even when a model supplies the component
target, for example `const Fetch = fetch` used in `<Fetch/>`. A direct
`fetch(url)` still runs at the call site. JSX evaluation allows both
classic and automatic output. In `<div key={guard()} title={save()}/>`,
the automatic runtime can evaluate `save()` before `guard()`. A key
expression cannot prove that a later prop or child was guarded. Both
orders still evaluate an unconditional key before the next statement
on normal completion. Guard and cleanup checks keep each order consistent
across the element, including nested tags. TypeScript falls back to
`createElement` for a key after a nonliteral spread or an object literal
that itself contains a spread. A plain literal such as `{...{a: 1}}`
still permits the automatic runtime to evaluate the key last. Even an
intrinsic tag can throw in the JSX factory, for example when it coerces
a key. A handler can then bypass calls following the element. A fragment
also invokes the factory after its children. Looking up the classic factory
or fragment type can throw before any prop or child runs.
Consequently, `begin(); return <div x={release()}/>` can report missing
cleanup even in an app built with the automatic runtime.

Alternative targets of one call have no order relative to each other.
For example, `(flag ? authorize : write)()` cannot guard its own write.
When a separate TS/JS call might invoke a guard or a different target,
dominance of that call alone cannot establish coverage. This includes open
sites with only one known target, such as a package edge whose other
possible targets are unknown. A guard query without `require_checked_error`
checks invocation only. A call to a known local guard can count even if it
throws and a catch block swallows the exception. An indirect call inside a
protected region can instead throw *before* invocation if its value is
non-callable. A single known callable target then cannot prove coverage.
For cleanup, this uncertainty also matters when the exception leaves the
function. For example, `const done = flag ? release : null; begin(); done()`
can fail before invoking `release`. A saved method that always holds a
function can also produce Unknown. A direct function declaration avoids
this uncertainty.

A switch tests the case expressions before entering its default arm, even
when that arm appears first. Where control flow establishes the order across
blocks, guard and cleanup queries follow it. Within a block they follow
operation order.

Class declarations and expressions evaluate their base and computed names
in the surrounding scope. Static field initializers, static blocks and
decorator application can also transfer control to a handler. This includes
legacy TypeScript decorators on constructor and method parameters. Their
expressions read bindings and `this` in the enclosing scope. Computed keys
on abstract or declared members and overload signatures cannot prove that
a guard ran. Legacy decorators on erased members can still throw. Parameter
decorators identify legacy emit. Otherwise the graph includes both standard
and legacy evaluation orders when they differ. For example, a member
decorator can throw before a class decorator factory runs under legacy emit.
Decorator expressions on a member and its parameters run before the group
is applied. Shared paths can overstate failures, as can a harmless initializer.
Instance initializers run during construction. A private brand check
such as `#field in value` can transfer control to a handler after evaluating
the right operand because a primitive operand throws.

Reading or writing a binding can throw before a call starts, including
during argument evaluation. A plain assignment evaluates the right side
before writing. A compound assignment first reads the old value. Writes to
a `const` or import can throw even after initialization. A `var` binding may
still hold `undefined` when called. Its arguments run before the call fails.
Inside a protected region, a preceding initializer in an enclosing statement
list can establish initialization. A skipped branch or a call from a closure
can leave it uncertain even when the closure happens to run later.

For `obj[key] = guard()`, evaluating `obj` or `key` can fail before the call.
The property write itself can fail only after the call returns. In JSX,
evaluating the component or copying a spread prop can throw before a later
attribute runs.

In a derived constructor, reading `this` or accessing a member of `super`
can throw before `super()` returns. This includes reads inside arrows.
The analysis recognizes a preceding standalone `super()` on the enclosing
path. It can report extra failures when several branches initialize `this`.

For `let`, `const` and class bindings, the analysis allows failure before
the declaration finishes, across switch arms that can skip initialization,
and while evaluating a loop's iterable before the first binding. A closure
can run before a captured binding initializes, even when its body appears
later in the source. Allowing that path can overstate failures for closures
that always run after initialization. Unbound reads can throw except in
`typeof` checks and for `undefined`, `NaN` and `Infinity`.

`missing_guard` and `missing_cleanup` return violations. `guard_outcomes`
returns one [`PolicyResult`] per protected operation, so *proved*, *refuted*,
and *could not decide* are separate answers rather than presence or absence in
a list. See [Guard outcomes](#guard-outcomes).

```rust
#[polint::rule(id = "local/require-auth-before-dangerous-call", description = "Auth guard", severity = "error")]
pub(crate) fn require_auth_before_dangerous_call(
    ctx: &mut RuleCtx<'_>,
    control: ControlFlow<'_>,
) -> RuleResult {
    let query = GuardQuery::new(
        EventPattern::call("dangerous_exec"),
        GuardPattern::call_any(["authorize", "require_admin"]),
    );

    for violation in control.missing_guard(query) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "dangerous calls require authorization"));
    }

    Ok(())
}
```

```rust
#[polint::rule(id = "local/transaction-cleanup", description = "Transaction lifecycle", severity = "error")]
pub(crate) fn transaction_cleanup(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut query = LifecycleQuery::new(
        EventPattern::call("Begin"),
        EventPattern::call("Rollback"),
    );
    query.require_error_cleanup = true;

    for violation in control.missing_cleanup(query) {
        ctx.report(violation.diagnostic(ctx.rule_id(), "transaction begin requires cleanup"));
    }

    Ok(())
}
```

```rust
#[polint::rule(id = "local/guard-outcomes", description = "Guard outcomes", severity = "error")]
pub(crate) fn guard_outcomes(ctx: &mut RuleCtx<'_>, control: ControlFlow<'_>) -> RuleResult {
    let mut query = GuardQuery::new(
        EventPattern::call("SaveRecord"),
        GuardPattern::call_any(["CheckAccess"]),
    );
    query.require_checked_error = true;

    for result in control.guard_outcomes(query) {
        // `diagnostic` is `None` for a covered operation: there is nothing to
        // report as a finding. Report coverage from the outcome itself.
        if let Some(diagnostic) = result.diagnostic(ctx.rule_id(), "guard contract not satisfied") {
            ctx.report(diagnostic);
        }
    }

    Ok(())
}
```

## Guard Outcomes

`ControlFlow::guard_outcomes` answers one question per protected operation:
does the required guard cover it?

| `PolicyOutcome` | Meaning | `diagnostic()` |
|---|---|---|
| `Covered` | The contract was proved within the documented scope. | `None` |
| `Violation` | The contract was refuted. | `Some(_)` |
| `Unknown` | The operation was examined and the engine could not decide. | `Some(_)` |
| `NotAnalyzed` | The operation was never examined. Queries never return it. | `Some(_)` |

Every result carries `reason` evidence naming what decided it:

| `reason` | Outcome |
|---|---|
| `guard_dominates_operation` | Covered without `require_checked_error`. |
| `checked_error_exits` | Covered: the error was tested and its path cannot reach the operation. |
| `guard_missing` | Violation: no matching guard call in this function. |
| `guard_not_ordered_before` | Violation: the only matching guard runs after the operation. |
| `guard_does_not_dominate` | Violation: the guard runs on only some paths to the operation. |
| `result_never_tested` | Violation: the analysis found no branch testing the guard's returned error. |
| `error_path_reaches_operation` | Violation: the error was tested but the error path falls through to the operation. |
| `identity_mismatch` | Violation: the guard's argument and the operation's argument provably do not alias. |
| `identity_reassigned` | Violation for a proven replacement, Unknown when the write might preserve the value. |
| `ambiguous_error_definition` | Unknown: the tested place carried the guard's error and was then overwritten. |
| `alias_indeterminate` | Unknown: no decisive alias answer relates the two arguments. |
| `argument_position_out_of_range` | Unknown: a bound position is past the call's argument list. |
| `cross_body_identity` | Unknown: the guard and the operation are not in one MIR body. |
| `partial_nil_test` | Unknown: the comparison does not prove non-nil on its other edge. |
| `unrecognized_error_test` | Unknown: the branch on the guard's error is not a nil comparison. |
| `missing_branch_block` | Unknown: the error test has no CFG node. |
| `missing_error_edge` | Unknown: the branch block has no `True`/`False` successor. |
| `missing_guard_operation` | Unknown: the guard call has no MIR operation. |
| `missing_block_ids`, `empty_relation` | Unknown: see [Unestablished dominance](#unestablished-dominance). |
| `shared_finally_completion` | Unknown when every apparent bypass or every path from a checked error to the operation crosses a shared `finally` continuation that merges normal and abrupt exits. |
| `guard_outcome_error_path_budget` | Unknown, `policy_status = budget_exceeded`: the error-path search hit its block cap. |

### What Covered Means

`Covered` is scoped to the **control dimension**. With
`require_checked_error = true` it means all four of:

1. the guard call's basic block dominates the operation's block;
2. a branch tests the value the guard's result reached, and that branch's block
   also dominates the operation;
3. the branch's nil test proves non-nil on its other edge; and
4. the block the error edge enters cannot reach the operation's block in the
   normal-control view.

In TypeScript and JavaScript the assignment of the guard result must
dominate the test. If a catch resumes after a throwing guard, the test
may read an old value. The query can also return `Unknown` when a closure
or direct `eval` can replace the result before the test. This includes
writes in case tests that appear after a default arm but run before it.
For `o.e = guard(); if (o.e != null) return`, the query recognizes a
possible test and answers `Unknown`. This includes optional reads such as
`o?.e` and `o?.["e"]`. A property read can differ from the
assigned value because of a setter, conversion or write through an alias.
This also applies to a local object initialized with `{}` because the
analysis does not prove that the write creates an own data property.
The query can miss a test of a result carried through an object
initializer, destructuring or a chain of assignments. In those cases
`result_never_tested` can be a false positive.

A shared `finally` block can make a return
appear to fall through. For example, in
`try { if (e != null) return } finally {} op()`, the error edge enters
the finalizer but never resumes at `op`. The query returns `Unknown`
when the only apparent path depends on that choice of continuation.
An operation inside the finalizer itself can still give a `Violation`.

It does **not**, on its own, mean the guard authorized the value the operation
consumed. Every covered result carries `identity_binding` evidence saying which
identity claim it makes; without `argument_binding` that value is `unchecked`,
and a function that checks one actor and then acts on a different one is
`Covered` with `identity_binding = unchecked`.

### Argument Identity

`GuardQuery::argument_binding` relates one guard argument to one protected-call
argument by zero-based source position:

```rust
query.argument_binding = Some(ArgumentBinding::new(1, 1));
```

The query then answers identity with the cheapest sufficient evidence:

| `identity_binding` | Established by |
|---|---|
| `same_place` | The two arguments are the same place. |
| `projection_extension` | The consumed place is a projection of the authorized one, such as `actor.TenantID` after `actor`. |
| `must_alias` | An alias answer says the two places must alias. |

A `NoAlias` answer refutes the binding (`identity_mismatch`). Every other alias
answer — may-alias, partial-alias, unknown, or **no row at all** — is
`alias_indeterminate`, not coverage. In real Go that is a common answer:
interface receivers, method values, and struct-embedded actors all depend on
pointer-target precision the engine does not have.

Alias answers are flow-insensitive, so a bound identity is checked again against
the operations between the guard and the protected call. A write to either
bound place's root there answers `identity_reassigned`. In Go, a source with
a different root refutes the binding. In TypeScript and JavaScript a
different name can still hold the guarded value. A refutation requires
evidence that the source cannot alias the guarded value. A write through
a projection or a read from an iterator can leave the identity unknown.
Switch tests and JSX keys can run in a different order from their source
positions. A direct `eval` in another closure in the same file can also
invalidate the identity of a free variable shared by both closures.
If a write outside the source interval can occur between the calls
on a control-flow path, the identity check returns `Unknown`. The same
applies when a TypeScript or JavaScript operation such as destructuring
can overwrite bindings and the affected places are unknown. A ternary or
short-circuit expression can select either operand. For example, a guard
on `flag ? y : x` does not prove that the argument was `x`.
Even two identical arms can lose the identity proof. JavaScript saves each
argument before evaluating the next one. In `op(x, x = y)`, the first
argument is the original value. In `guard(x, x = y); op(x)`, the guard sees
the original value and the operation sees the replacement. When a write
inside either call cannot be ordered against the bound argument's read,
the identity check returns `Unknown`. A conditional write that does not
dominate the operation also leaves identity unknown.
The result of assigning or updating a property can differ from a later
read, for example when a setter ignores the value or a typed array converts
it. A fulfilled promise can also differ from the operand of `await`, and
the caller supplies the value of a resumed `yield`. The operand alone
cannot prove the identity of the expression result.

A catch parameter or block declaration can hide an outer binding of the
same name. A guard on the inner value does not cover the outer value just
because the names match. Destructuring assignment returns the original
right-hand value even if the pattern overwrites its source. Computed keys
and member destinations in nested patterns run in evaluation order. A default
initializer can be skipped. Runtime enum member initializers run in
declaration order and can throw or change the value being checked.
Leaving a `for...of` or `for await...of` loop
early can transfer control to an enclosing handler if closing the iterator
fails. An uncaught failure exits the function before cleanup following the
loop. A `continue` targeting that same loop keeps the iterator open.
Closing a generator at a suspended `yield` can return directly through
enclosing `finally` blocks. A `catch` alone cannot ensure that cleanup
after the yield runs.
Advancing an iterator, resuming a suspended operation, reading a property
or binding, assigning a binding, running class initializers and looking up
the JSX factory can also fail without a local handler.
A cleanup following one of these operations may therefore be reported
as missing even when the particular property read cannot throw. This
includes `x?.y` when `x` always holds null. Similarly, a `for...in` over
null has no iterations at runtime but can retain an exceptional path.
A `finally` block can cover both normal and exceptional exits.

An unhandled exception from a TS or JS call can exit the function. For a
start call with no local handler, the cleanup obligation begins when the
call returns normally. In `begin(); work(); release()`, an exception from
`work` can skip `release`. A same-function check cannot establish whether
the helper throws. If that is the only possible bypass, the result is
Unknown and appears with `report_unknown_coverage`. An early return
skipping cleanup still yields a violation. If a local handler can resume
after the start throws, the check also follows that path.

Comparisons with `null` other than equality or inequality can throw during
conversion, so an enclosing handler can bypass a later guard.
A spread at or before a bound argument leaves its runtime position uncertain.

Postfix updates such as `guard(x++)` pass the previous value. A later
`op(x)` cannot rely on that guard. A write after a protected call can
also reach its next execution through a loop.

An intervening call can change a captured binding. Assignments from nested
functions, including writes in destructuring defaults and computed keys,
can make identity unknown even without an explicit intervening call.
For a property argument such as `x.p`, a write through another binding
can invalidate the proof because the two bindings may refer to the same
object. This includes deleting a property. A call between two reads can
mutate the object, so it can also prevent a proof, even for an unrelated
call. The same applies to a write to an unrelated property. When a key is
unknown, two indexed reads cannot establish identity just because their
places share the same unknown index. For a projected argument, the
analysis looks for a single known data property on a local object or array
literal, such as `items[0]`. Its initialization must dominate the guard.
A conditional assignment can leave a getter in place. A call since
initialization can install an accessor. Deleting a property before the
guard can expose an inherited getter. Even an optional deletion such as
`delete x?.p` in a getter can invalidate the proof. Repeated getter reads can return
different values. A guard can also mutate the object through its receiver,
another argument or a saved alias. For a property comparison, the check
requires a direct, single-argument guard and can give up on seeing a copy
of the object, even if the alias is never used. A path through
`await` or `yield` between reads also leaves identity unknown because the
object can change during suspension. Getters and coercion can run code
implicitly. Even a nested call such as `items.reverse()` in an unused
getter can therefore cost a proof. A catch parameter remains distinct
from an outer variable of the same name when a `var` initializer writes
to it. Reusing the name in a later block or declaration creates a
distinct binding even without an initializer. This distinction also
applies when checking which guard result a branch tests. A nested function
or getter can replace the result before the test. Even a nested write that
never runs can make the check return `Unknown`. For a nonlocal name the
check considers writes in the same file.

Block functions and classes in a switch hide outer bindings across all
case tests and arms. The discriminant still uses the enclosing scope.
In an object literal, `{ __proto__: p }` can expose an inherited getter.
Only the computed form `{ ["__proto__"]: p }` of these two expressions
creates an own data property.

An imported live binding can change inside another module. In non-strict
CommonJS, writing to `arguments[0]` can change the first parameter. The
identity check can miss both changes and report `Covered`.

An optional guard call can appear skippable even when its binding is always a function. This can
produce a false violation.

Positions index a call's source-order arguments and never its receiver. Variadic
packing is not modelled, so a position past a variadic callee's fixed parameters
names whichever source argument sits there. Cross-package identity is not
attempted.

### Documented Limits

These are real limits of the model, not gaps in a particular run:

- **Same function only.** `max_depth` above `1` does not enable interprocedural
  search. A guard that lives in a helper is not seen, so the operation reads as
  a violation.
- **`panic`, `log.Fatal`, and `os.Exit` are not exits.** Treating a call as
  terminating needs a callee-effect model that does not exist. An error path
  that ends in one of them still "reaches" the operation and is reported as
  `error_path_reaches_operation`. This is a known false positive and the reason
  `require_checked_error` is opt-in.
- **The nil test is syntactic.** A branch that tests the result directly
  without a recognized nil comparison answers `unrecognized_error_test`.
  More complex tests can hide the link to the result and cause a false
  `result_never_tested` violation. In TypeScript this includes `if (!e)`
  and `if (e === undefined || e === null)`. A direct `if (e == null)`
  checks both null and undefined.
- **Go block scope is not modelled.** Two `err` variables in nested scopes are
  the same place, so a shadowed rebinding answers `ambiguous_error_definition`
  rather than being called a different value.
- **`defer`-based recovery, `errgroup`, and channel-carried errors are out of
  scope** and answer `Unknown`.
- **One guard, one operation.** When several guards match, the engine reports
  the most favourable answer, preferring proved over undecided over refuted.

## Query Vocabulary

- `GuardQuery::new(event, guard)` requires an event and one guard pattern.
- `LifecycleQuery::new(start, cleanup)` requires a start event and cleanup
  event.
- `GuardPattern::call_any([...])` is an explicit list of canonical call names.
- `EventPattern::call(...)` is supported for guard and lifecycle queries.
  `EventPattern::write_field(...)` is still preview vocabulary and returns no
  control-flow results.
- `max_paths` caps returned violations and reports budget evidence when
  truncated.
- `minimum_precision` filters the private call facts considered by the query.
- `max_depth` is present for a stable query shape, but the current engine only evaluates
  same-function depth. Values above `1` do not enable interprocedural search yet.
- `require_error_cleanup` is surfaced as evidence. A cleanup call clears a start
  when it post-dominates that start, which one call reaching every exit does.
  Separate cleanup sites on different exits can still be reported. One
  shared cleanup in a `finally` block can cover every exit.
- `report_unknown_coverage` (default `false`) decides what happens when the
  dominance or post-dominance relation cannot answer. See
  [Unestablished dominance](#unestablished-dominance). `guard_outcomes` always
  reports unestablished dominance and ignores this field.
- `require_checked_error` (default `false`) is read only by `guard_outcomes`.
  See [What covered means](#what-covered-means).

## Unestablished Dominance

A guard clears an event only when the guard's basic block dominates the event's
block; a cleanup clears a start only when it post-dominates the start. Two
inputs can be missing:

- `missing_block_ids` — one of the two calls has no CFG node, so it maps to no
  basic block.
- `empty_relation` — the run produced no rows for the relation at all, so
  dominance was never computed.

With `report_unknown_coverage = false` (the default) both cases suppress the
result, which keeps the ordering-only behavior a query has without CFG relation
facts. Absence of a diagnostic under that default therefore means "no result",
not "proved covered".

With `report_unknown_coverage = true` those cases become an explicit result with
`policy_status = unknown`, `policy_precision = unknown`, and
`dominance_evidence` naming the missing input. Such a result carries no
`uncovered_path` and no `evidence_v1`: there is no path to claim when the
relation that would have proved coverage was unavailable.

Emitted results always carry `dominance_evidence`:

| Value | Meaning |
|---|---|
| `dominator_relation` | The block relation answered the lookup. For `missing_guard` and `missing_cleanup` that means every candidate was refuted; for `guard_outcomes` it is also what a proved result carries. |
| `no_guard_candidate` | No matching guard call was ordered before the event. |
| `no_cleanup_candidate` | No matching cleanup call was ordered after the start. |
| `missing_block_ids` | A call had no CFG node (unknown result only). |
| `scheduled_callback` | The runtime controls when the protected operation runs. |
| `alternative_call_target` | The guard or cleanup site is open, has a target outside the policy, or could throw before invocation. |
| `possible_call_exception` | An intervening call could throw out of the function before cleanup. |
| `empty_relation` | The relation had no rows (unknown result only). |

Returned diagnostics include the common policy evidence header documented in
[evidence.md](evidence.md), plus target, function, control scope, required
guard or cleanup, uncovered path, order-source, call status, call precision,
confidence when available, and budget evidence when truncation occurs. Results
remain conservative and heuristic because matching calls and lifecycle identity
are not semantic resource proofs. The `order_source` evidence is
`cfg_operation_order` when CFG rows are available, otherwise
`mir_operation_order` or `source_span`.

`ControlFlow<'_>` is not the raw `Cfg<'_>` view. `Cfg<'_>` remains a reserved
raw capability and is not the supported rule-authoring path for guard or
lifecycle policies.

`examples/go-guard-outcomes/` is a synthetic Go corpus that pins one outcome per
shape, including the two that are honestly undecidable.

## Scope And Budget

Requesting `control_flow` requests cross-file analysis, so the run loads every
discovered file no matter how narrow a rule's `files` list is; `files` narrows
reporting only. A `polint/scope` note reports the difference. For Go, the
analysis is bounded by `[languages.go] semantic_timeout_ms` (and the
`POLINT_GO_SEMANTIC_TIMEOUT_MS` override), and exhausting it blocks the rule
with `polint/capability` diagnostics rather than answering from partial facts.
See [Bounding a Go semantic scan](../CONSUMER-SETUP.md#bounding-a-go-semantic-scan).

## Template Starters

`polint new-rule go require-sensitive-write-guard --template
sensitive-write-guard` scaffolds a guard-before-sensitive-call policy.
`polint new-rule go require-transaction-cleanup --template transaction-cleanup`
scaffolds a same-function cleanup policy. Generated templates use
`ControlFlow<'_>` and the query-object style shown above, with fixtures that
users can edit to their local guard, write, begin, and cleanup APIs.
