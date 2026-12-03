# Iteration 2 research: the next correctness step for the JS/TS call graph

Date: 2026-12-03. Engine: polint 0.5.9 (`0c5fde1a`, after #160).

This is a research report. It changes no analyser code.

## TL;DR

1. Turn off the old walker. A prototype raises tune recall (exact + conservative) from 75.0% to 89.0% and zod from 59.1% to 91.7%, with 0 wrong exact targets and no CPU cost.
2. Then claim exact at a site with one target whose only open reason is an escaped object. Exact recall goes from 47.5% to 61.3% (held-out 32.3% to 48.3%); 0 of 1,339 such executed sites were wrong.
3. Zod's conservative precision cannot reach 70% by narrowing. Three sites hold 127 of its 132 unobserved targets, and all those targets are real. The "67% refined" number is a bench double count.
4. Held-out exact is lower because its construct mix differs, not because of overfitting: the held-out mix with tune rates gives 32.8%; measured is 32.3%.
5. The refined plan finds the same targets at every site of all 15 packages and costs 1.8 to 3.7 times the wall time. Remove it as a call-edge layer.

## How this was measured

- `make js-bench JS_BENCH_ARGS="--no-cost --out … --keep-dumps …"` on `0c5fde1a`. No TypeScript compiler was set, so there is no typed plan in this run.
- All per-edge numbers come from the kept fact dumps and the committed recordings, with the bench's own site and callee matching (`report.Facts`, `report.classify_cause`).
- Prototypes were two throwaway switches in the engine. They were measured on all 15 packages and then reverted. They are not in this branch.
- `perf` is blocked on this host (`perf_event_paranoid = 4`). Cost is CPU seconds from `/usr/bin/time`, 3 runs, on a loaded machine. No instruction counts are given.
- Tune and held-out numbers are always in separate rows. Held-out rows are pooled counts only. No held-out example was read to choose an option.
- "Cause" is the bench's reading of the call text (`classify_cause`). It is a triage, not a proof.

## Measured state

All headline numbers of the task brief reproduce. Three statements in the brief need a correction.

| Measure (no types) | Brief | Measured | Target |
|---|---|---|---|
| Pooled recall, exact + conservative | 75.0% | 75.0% (2,535 / 3,382) | 80%, floor 75% |
| Pooled recall, exact | 47.5% | 47.5% (1,607) | 60% |
| Pooled recall, exact-complete | – | 42.4% (1,434) | – |
| Zod recall, exact + conservative | 59.1% | 59.1% (773 / 1,308) | 65% |
| Exact precision, wrong exact targets | 100%, 0 | 100%, 0 (tune and held-out) | 100%, 0 |
| Held-out recall, exact | 32.3% | 32.3% (1,759 / 5,453) | within 5 points of tune |
| Held-out recall, exact + conservative | – | 88.1% (4,802) | – |
| Heuristic edges, tune | about 50,000 | 49,644 (async 46,124; zod 3,439; axios 53; commander 28) | 0 |
| Heuristic edges, held-out | – | 334 | 0 |
| Refined plan against base plan | same edges | same targets at every site, 15 packages | – |

Corrections:

1. **Zod conservative precision is 43% on both plans.** The refined 67% (and the 87% before #160) is a bench artifact. The refined scorer puts a target in the conservative tier when any raw row claims it conservative, even when another row claims it exact at the same site. On zod, 848 targets are counted in both tiers. They are all correct, so they raise the ratio. On the other 14 packages the count is 0.
2. **The object-literal and namespace gap is 125 edges, not 163** (zod 65, axios 38, dayjs 9, chalk 6, underscore 6, async 1). This is the bench's gap ranking for edges with no target.
3. **Zod's large gap is not "no target". It is the heuristic tier.** Of the 535 zod edges not at exact + conservative, 426 are found by a heuristic edge only and 109 have no target.

Conservative precision at executed sites (base plan, lower bound):

| Package | Pooled over targets | Mean per site | Sites with every target observed | Unobserved targets at sites wider than 10 |
|---|---|---|---|---|
| axios | 269 / 300 (90%) | 98% | 238 / 249 | 22 of 31 |
| zod | 99 / 231 (43%) | 95% | 84 / 89 | 127 of 132 |
| commander | 265 / 283 (94%) | 98% | 249 / 259 | 0 of 18 |
| async | 160 / 924 (17%) | 54% | 36 / 116 | 610 of 764 |
| chalk | 13 / 13 (100%) | 100% | 13 / 13 | 0 |
| dayjs | 68 / 68 (100%) | 100% | 68 / 68 | 0 |
| underscore | 54 / 303 (18%) | 43% | 6 / 31 | 238 of 249 |
| held-out, pooled | 3,043 / 3,411 (89%) | – | – | 33 of 368 |

## Gap breakdown

### Where every observed edge is today (tune set, 3,382 edges)

| Cause | Edges | Exact-complete | Exact, site open | Conservative | Heuristic only | No target |
|---|---|---|---|---|---|---|
| Call of a local name | 1,223 | 1,114 | 20 | 43 | 16 | 30 |
| Member of an import or namespace | 816 | 275 | 108 | 291 | 137 | 5 |
| Method on another local value | 261 | 0 | 0 | 56 | 146 | 59 |
| Call of a parameter | 240 | 8 | 0 | 67 | 160 | 5 |
| Method on a parameter | 231 | 0 | 44 | 86 | 76 | 25 |
| Method on `this` | 199 | 0 | 0 | 152 | 11 | 36 |
| Callback run by a built-in | 163 | 1 | 0 | 130 | 0 | 32 |
| `.call` / `.apply` / `.bind` | 98 | 0 | 0 | 84 | 0 | 14 |
| `new` | 94 | 27 | 1 | 4 | 62 | 0 |
| Other (literal member, computed key, call result, IIFE) | 57 | 9 | 0 | 15 | 13 | 20 |
| **Total** | **3,382** | **1,434** | **173** | **928** | **621** | **226** |

### By package (tune set)

| Package | Edges | Exact | Conservative | Heuristic only | No target |
|---|---|---|---|---|---|
| axios | 675 | 301 | 269 | 34 | 71 |
| zod | 1,308 | 674 | 99 | 426 | 109 |
| commander | 318 | 34 | 265 | 15 | 4 |
| async | 637 | 325 | 160 | 146 | 6 |
| chalk | 72 | 43 | 13 | 0 | 16 |
| dayjs | 112 | 34 | 68 | 0 | 10 |
| underscore | 260 | 196 | 54 | 0 | 10 |

### Held-out set, pooled (5,453 edges)

| Cause | Edges | Exact | Conservative | Heuristic only | No target |
|---|---|---|---|---|---|
| Call of a local name | 1,519 | 1,468 | 27 | 0 | 24 |
| Method on another local value | 1,312 | 79 | 1,035 | 50 | 148 |
| Method on `this` | 1,096 | 0 | 937 | 51 | 108 |
| Method on a parameter | 503 | 6 | 338 | 59 | 100 |
| Member of an import or namespace | 353 | 55 | 288 | 0 | 10 |
| All other causes | 670 | 151 | 418 | 19 | 82 |
| **Total** | **5,453** | **1,759** | **3,043** | **179** | **472** |

### What the 621 heuristic-only edges are

The engine has two sources of a heuristic answer. They need different fixes.

| Source | Packages | Edges found only this way | What happens |
|---|---|---|---|
| The old walker's row at a site the value flow did not "name" | zod 426, axios 34, commander 15; held-out 179 | 475 tune | The value flow finds the right functions. But the callee set also holds an unknown value, so the site keeps the walker's earlier answer (`described.rs:1346-1355`). One walker row makes the whole site `Heuristic` (`ts/points_to.rs:89-97`). |
| Rest parameters, spread arguments and `apply` | async 146 | 146 tune | The solver fills parameters from a spread, and fills a rest parameter, at `Heuristic` precision (`points_to/solver.rs:1060-1082`). On async this makes one set of 166 functions that reaches 298 sites: 46,124 edges. |

Zod's 426 are mostly its `$constructor` factory: `new ZodObject(def)` (61), `ZodType.init(inst, def)` (103), `initializer(inst, def)` (108), `parse.parse(...)` on a namespace whose member is a call result (60), and `schema._zod.run(...)` (89).

### What the 928 conservative edges are, by the reason the site is open

| Open reason | Targets at site | Tune edges | Held-out edges | Wrong if claimed exact (tune / held-out) |
|---|---|---|---|---|
| Escaped object (export object, namespace, `module.exports`) | 1 | 256 | 853 | 0 / 0 |
| Inward parameter | 1 | 227 | 585 | 0 / 1 |
| Callback to a built-in (`Unknown`) | 1 | 128 | 44 | 0 / 0 |
| Inward `this` | 1 | 52 | 1,156 | 0 / 0 |
| Outside value | 1 | 6 | 9 | 1 / 1 |
| Any reason | 2 or more | 247 | 385 | not applicable |

"Wrong if claimed exact" counts executed sites where the one conservative target was never called.

### What the 226 no-target edges are (tune)

| Group | Edges | Example |
|---|---|---|
| Members installed at run time by zod's factory | about 45 | `this.check(...)`, `this.clone(...)`, `x._zod.run(...)` |
| Callbacks run by built-ins | 31 | `this.emit(...)` to listeners (commander 4), `array.map(f)` |
| Callee is a parameter or a returned closure | 30 | `fn()` in zod `core.ts:124` |
| Computed keys | 17 | `styles[name]` (chalk 10), `processors[ch._zod.def.check]` |
| `.call` / `.apply` on a value with no set | 14 | `sourceFunc.apply(context, args)` |
| Other members on local or parameter values | about 89 | axios `adapter.get(config)`, dayjs `e.date()` |

## Prototype results

Two throwaway switches, base plan, all 15 packages. Control equals the committed 0.5.9 numbers.

- **C, no walker:** `collect_callable_flows` returns nothing.
- **A, name all:** a site whose callee set holds functions beside an unknown value is always named, as #160 does for outside receivers.

| Measure | Control | A | C | A + C |
|---|---|---|---|---|
| Tune recall, exact + conservative | 75.0% | 89.2% | 89.0% | 89.4% |
| axios | 84.4% | 88.3% | 89.3% | 89.3% |
| zod | 59.1% | 92.7% | 91.7% | 92.7% |
| commander | 94.0% | 98.7% | 98.7% | 98.7% |
| async, chalk, dayjs, underscore | 76.1 / 77.8 / 91.1 / 96.2% | same | same | same |
| Tune recall, exact | 47.5% | 47.5% | 47.5% | 47.5% |
| Tune recall, exact-complete | 42.4% | 34.7% | 34.7% | 34.7% |
| Tune heuristic-only observed edges | 621 | 154 | 146 | 146 |
| Tune heuristic edges | 49,644 | 46,146 | 46,138 | 46,138 |
| Wrong exact targets, tune and held-out | 0 | 0 | 0 | 0 |
| Held-out recall, exact + conservative | 88.1% | 90.1% | 90.9% | 90.9% |
| Held-out recall, exact | 32.3% | 32.3% | 32.3% | 32.3% |
| Held-out heuristic edges | 334 | 132 | 4 | 4 |
| Observed edges that lose their only target | 0 | 0 | 1 tune, 24 held-out | 1 tune, 24 held-out |

Three side effects of C, each with its cause:

1. **Exact-complete falls by 260 edges on zod.** The edges stay exact. Without a walker row at the site, the value flow writes its open marker on the real site (`value_flow.rs:596-604`), so 258 `core.$constructor(...)` calls on an ES namespace get an unresolved row. An ES namespace export cannot be written from outside. The PR must keep these sites complete.
2. **25 heuristic-only edges lose their target** (axios 1, one held-out package 24, all "method on `this`"). No tier counts them today. Only the old recall column does.
3. **Zod's pooled conservative precision falls from 43% (99 / 231) to 25% (525 / 2,090).** 1,552 of the 1,565 unobserved targets are at 32 sites wider than 10 targets. At sites with 10 targets or fewer, precision is 96% (319 / 332). Mean precision per site is 91%. See open question 1.

CPU seconds for one base dump (user time, median of 3; the machine was loaded):

| Package | Control | No walker | Peak memory, control / no walker |
|---|---|---|---|
| zod | 10.8 | 10.7 | 736 / 734 MB |
| async | 5.6 | 5.6 | 399 / 399 MB |
| axios | 2.1 | 2.0 | 198 / 193 MB |
| commander | 0.78 | 0.70 | 100 / 104 MB |
| node-forge | 5.8 | 5.6 | 491 / 500 MB |
| acorn | 1.5 | 1.5 | 176 / 175 MB |

## Options, ranked by gain ÷ risk

### 1. Retire the walker's flow rows

- **Change.** Remove `project_ts_callable_flows` and `ts/callable_flow/extract.rs` (9,901 lines). A site the value flow leaves unnamed gets the functions of its callee set as conservative candidates and stays open. Keep ES namespace member sites complete (side effect 1).
- **Recall, exact + conservative.** axios +4.9, zod +32.6, commander +4.7 points; others 0. Tune 75.0% to 89.0%. Held-out 88.1% to 90.9%.
- **Precision.** Exact stays 100%, 0 wrong. Conservative: axios 90% to 90% (302 / 334), commander 94% to 94% (280 / 299), zod 43% to 25% pooled (96% at sites of 10 targets or fewer).
- **Heuristic edges.** Tune 49,644 to 46,138 (the rest is async, option 3). Held-out 334 to 4.
- **Cost.** CPU and memory flat within noise. Instructions not measured.
- **Files.** `ts/semantic_graph_build.rs`, `ts/semantic_graph_build/value_flow.rs`, `ts/constraints/described.rs`, `ts/callable_flow/` (deleted), `analysis_kernel/name_match_tests.rs`. Rules get the result through `CallGraph`.
- **Test plan.** Per-edge comparison of every observed edge on all 15 packages and all tier views: no edge leaves exact or exact + conservative. A fixture for a namespace member call whose target is a factory result (zod's `parse.parse` shape), one for a `new` of a factory-made constructor, and one that pins a namespace site as complete. Construct cases under `constructs/`, one held out.
- **Risk.** Low for recall. The measured zod precision falls; this needs the decision in open question 1. 25 heuristic-only edges go away.

### 2. Claim exact at a single-target site whose only open reason is an escaped object

- **Change.** `site_claim` (`ts/points_to.rs:367`) returns `Open` for every inflow. For the inflow `EscapedObject`, with one function in the set and no internal write to the slot, return `Exact` with the boundary assumptions `no_outside_field_write` and `export_not_rewritten`. Both are already in TIERS.md (b) as assumptions that the stitcher checks again. The site keeps its unresolved row, so it counts as exact, not exact-complete.
- **Recall, exact.** Alone: tune 47.5% to 55.1% (axios +169 edges, zod +37, dayjs +20, async +17, chalk +12, underscore +1). After option 1: tune 61.3% (zod 69.4%, axios 71.6%). Held-out 32.3% to 47.9%, or 48.3% after option 1.
- **Precision.** 0 wrong at 1,109 executed sites today (256 tune, 853 held-out) and 0 at 1,339 after option 1.
- **Cost.** One more branch per call site. No new solve.
- **Files.** `ts/points_to.rs`, `analysis_neutral/points_to/tiers.rs`, `analysis_neutral/points_to/solver.rs` (grounds per slot), the stitch check of boundary assumptions, `docs/facts/`.
- **Test plan.** A composition fixture where package B writes a field of an object that package A exports: A alone claims exact, the stitched graph drops the claim to conservative. A fixture where the package itself writes the field twice: never exact. The bench gate of 0 wrong exact targets on both sets.
- **Risk.** Medium. It is a wider exact claim. It is true for the package alone and can be false after stitching, which is what the assumption records. The owner must accept this reading of "exact" (open question 2). Do not extend it to inward `this` or inward parameters: a subclass or a caller can change those inside ordinary use.

### 3. Model rest parameters, spread arguments and `apply` as array elements

- **Change.** A rest parameter is an array whose `$elements` slot holds the remaining arguments. A spread argument and `f.apply(x, args)` read that slot into every later parameter. The precision stays that of the values, not `Heuristic`. This is TIERS.md (c) rows 9 and 17.
- **Expected gain (not prototyped).** Async: 146 heuristic-only edges move to conservative, async recall 76.1% to at most 99.1%, tune recall +4.3 points at most. The 46,124 heuristic edges go to 0.
- **Precision.** The 166-function set becomes conservative unless option 5 narrows it. Expect async's pooled precision to stay near 17% until then.
- **Cost.** One slot per rest parameter. Not measured.
- **Files.** `analysis_neutral/points_to/solver.rs:1060-1082`, `ts/constraints/lower.rs:367-409`, `ts/constraints/described.rs`.
- **Test plan.** The `argument-flow/rest-and-spread` and `call-apply-bind` constructs with exact answers where the array is local. Per-edge check on async. A wrong-exact check: a rest array that escapes is open.

### 4. Fix the bench's precision measure

- **Change.** In `report.py`, a refined row's target counts in the conservative tier only when no row claims it exact at the same site. Add two columns to "Precision by tier": mean precision per site, and pooled precision at sites of 10 targets or fewer. Extend the zod driver (it enters 23% of zod's functions) to more schema types.
- **Effect.** Zod refined conservative precision reads 43%, equal to base. No engine change.
- **Files.** `tests/js-analysis-bench/report.py`, `selftest.py`, the zod driver under `observed/drivers/`, the README.
- **Risk.** None for the engine. It can land with option 1.

### 5. One answer for interop helpers and small wrappers

- **Change.** Give a function that only returns its parameter, or a fresh object that holds it, one result per call site. This covers Babel's `_interopRequireDefault`, underscore's `cb` and `optimizeCb`, and async's `once` and `onlyOnce`. It is a general construct, not a recogniser for one package.
- **Evidence.** Async: 75 sites of the form `(0, _x2.default)(...)` list 2 to 10 functions, because every import of a file shares one `default` slot: 154 unobserved targets. They also feed arguments to the wrong functions, which helps build the 166-function set. Underscore: 13 `iteratee(...)` and `predicate(...)` sites list the same 21 functions: 190 unobserved targets.
- **Expected gain (not prototyped).** Async conservative precision from 17% toward the 43% it has at narrow sites, and more if the wide sets shrink. About 69 async edges can become exact with option 2. Underscore from 18% toward 66%.
- **Cost.** More places per cloned call. Needs a size bound. Not measured.
- **Files.** `ts/constraints/described.rs`, `ts/constraints/lower.rs`.
- **Risk.** Medium to high. It is the first context-sensitive part of the solve. Do it after options 1 to 3.

### 6. Remove the refined plan as a call-edge layer

See open question 5. No accuracy gain. It removes a second answer and its cost.

### 7. The 226 edges with no target

No single construct is large. In order: built-in callbacks and `EventEmitter` listeners (31, platform model rows), computed keys with a known key set (17), `.call`/`.apply` on a value with no set (14). Zod's run-time installed members (about 45) are one library's pattern: a package model, not an engine change.

## Recommended next 3 tasks

| # | Task (one pull request each) | Result that a rule sees through `CallGraph` | Exit check |
|---|---|---|---|
| 1 | Retire the walker's flow rows; unnamed sites get conservative candidates; namespace sites stay complete. Include the bench precision fix (option 4). | Tune exact + conservative 75.0% to about 89%; zod above 65%; held-out about 91%; held-out heuristic edges 334 to 4 | No observed edge leaves a tier on 15 packages; exact-complete not below 42.4%; 0 wrong exact |
| 2 | Exact with `no_outside_field_write` at single-target escaped-object sites, checked again at stitch. | Tune exact about 61%; held-out about 48% | 0 wrong exact on both sets; composition test with an outside field write |
| 3 | Rest, spread and `apply` as array elements. | Async heuristic edges 46,124 to 0; tune heuristic-only edges 146 to 0 | `Heuristic` edges on the tune set are 0; per-edge check on async |

After these three, the pooled tune numbers should be near 93% exact + conservative and 61% exact. Option 5 is the next precision task.

## Open questions

### 1. Can zod's conservative precision reach 70% with no recall loss?

No, not by narrowing. Today 127 of zod's 132 unobserved targets are at 3 sites:

| Site | Targets | Observed | What the targets are |
|---|---|---|---|
| `schema._zod.run(...)`, `parse.ts:73` | 51 | 7 | 46 `inst._zod.parse` functions (one per schema type), 3 `wrapped`, 1 `run`, 1 `shim` |
| `schema._zod.run(...)`, `parse.ts:113` | 51 | 1 | the same 51 |
| `compute(this)`, `util.ts:1241` | 39 | 4 | 39 getters passed to `defineLazyInternal`, one per lazy property |

Every target is a real callee of the site. The run calls few of them because the driver enters 23% of zod's functions.

- **Arity** does not separate them: all 51 take `(payload, ctx)`. Feldthaus et al. also reject arity for JavaScript: a parameter-count match "would likely be too imprecise … yet still fails to be sound". An arity filter can lose recall, so it breaks rule 3.
- **Construction site of the receiver** does not help: `schema` is a parameter of an exported function. Any schema can arrive.
- **Splitting the tier** hides the edges and does not make them wrong. `CallEdgePrecision` is ordered and `non_exhaustive`; a new variant between `Conservative` and `Heuristic` would be an SDK addition for the owner to decide.

What does work: count precision so that 3 sites do not decide a package (option 4), and extend the zod driver. Async and underscore are different: their wide sets are partly false (option 5 and option 3).

**Owner decision needed:** keep the 70% gate on the pooled measure, or apply it to sites of 10 targets or fewer and report the wide sites apart. With the pooled measure, option 1 moves zod from 43% to 25% while adding 426 correct edges.

### 2. Is an exact claim that rests on "no outside code writes this exported field" acceptable?

TIERS.md (b) already lists `no_outside_field_write` and `export_not_rewritten` as boundary assumptions, and the stitcher is the place that checks them. The data: 0 wrong in 1,339 executed sites on 15 packages. But AGENTS.md says a wrong exact claim is the most serious defect. If the owner wants exact to hold without a stitch check, option 2 must use a weaker label, and the 60% exact target is then out of reach for classical analysis on this bench: without option 2 the exact tier stays at 47.5%.

### 3. Why is held-out exact 15 points lower?

The construct mix. It is not overfitting.

| Cause | Tune share | Tune exact rate | Held-out share | Held-out exact rate |
|---|---|---|---|---|
| Call of a local name | 36.2% | 93% | 27.9% | 97% |
| Member of an import or namespace | 24.1% | 47% | 6.5% | 16% |
| Method on another local value | 7.7% | 0% | 24.1% | 6% |
| Method on `this` | 5.9% | 0% | 20.1% | 0% |
| Method on a parameter | 6.8% | 19% | 9.2% | 1% |

- The held-out mix with the tune set's exact rate per cause gives 32.8%. The measured held-out rate is 32.3%.
- The tune mix with the held-out rates gives 42.9%. The 4.6 points that remain come mostly from one row: tune namespace members are ES modules (zod), held-out ones are CommonJS objects.
- Methods on `this` and on local objects are 44% of held-out edges and 14% of tune edges. Their exact rate is near 0 on both sets, and it should be: a subclass or a caller can replace the method.
- So the 5-point gate on the exact tier compares two different mixes. Option 2 narrows the gap to about 13 points and does not close it. A gate on exact recall per cause would test overfitting directly.

### 4. Can the heuristic walker edges be retired? What is lost?

Yes, now. See the prototype table. Lost: 0 edges in the exact and conservative tiers; 25 heuristic-only edges (1 tune, 24 held-out). Gained: 475 tune edges move from heuristic-only to conservative. Nothing must exist first for the walker. For the other heuristic source (async), rest and spread modelling must exist first (option 3). The lexical `SyntaxOnly` fallback (`calls/direct.rs:53-70`) is separate: it gives at most one target and found no observed edge alone on the tune set after option 1.

### 5. Why does the refined plan add nothing? Should it be removed?

- The base plan already runs the value-flow solve and the points-to solve. `calls`, `control_flow` and `dataflow` add control-flow relations, summaries, full type and alias facts and the data-flow store. None of them is an input of the TS call solve (`ts/points_to.rs:56-170`).
- The only rows the refined plan adds to call edges are summary-assisted copies of base targets, at no stronger precision. `CallGraph` keeps the strongest claim per site and callee, so the view is unchanged.
- Measured: targets per site and per tier are equal on 15 packages. Raw rows differ (zod 7,532 view rows against 17,864 raw rows).
- Cost of the refined dump against the base dump: zod 8.5 s against 4.7 s and 1,128 MB against 722 MB; async 8.4 s against 2.3 s and 1,233 MB against 389 MB.
- Nothing in the TS path produces a flow-sensitive set today, so there is no unused result that could strengthen an edge.

Recommendation: remove it as a call-edge layer. Keep the three capabilities, because `Calls`, `ControlFlow`, `DataFlow` and `Events` need their providers. Stop deriving the summary-assisted call rows for TS, and make the bench report one plan plus the typed plan. If the owner wants the deeper plan to improve edges, the first real use is a kill of reassigned local bindings before `site_claim`; no data here shows a gain from it.

### 6. What closes the object-literal and namespace gap on zod?

Option 1 closes most of it: zod goes from 59.1% to 91.7%. The edges were found by the value flow and then discarded in favour of the walker's heuristic row. After option 1, zod has 109 edges with no target (95 with variant A). About 45 of them are members that `$constructor` installs at run time with built names. That is one library's pattern: write it as a package model, and move it into the engine only when a second library needs it.

### 7. External sources

| Source | What it does | What it gives polint |
|---|---|---|
| Jelly, <https://github.com/cs-au-dk/jelly>; Laursen, Xu, Møller, "Reducing Static Analysis Unsoundness with Approximate Interpretation", PLDI 2024, doi:10.1145/3656424 | Subset-based points-to with one object per allocation site. Forced execution of module code gives hints (object, property name, value) for dynamic writes. Reported: recall 75.9% to 88.1% on 36 projects, precision −1.5%. | Object literals and namespaces as allocation sites: polint already does this (option 1 exposes it). Hints are stage 2 evidence per package version, never exact. They fit zod's run-time installed members. |
| Nielsen, Torp, Møller, "Modular call graph construction for security scanning of Node.js applications", ISSTA 2021, doi:10.1145/3460319.3464836 | Per-module summaries composed bottom-up. Reported: 84% of call sites with one callee, recall 98.6% on 12 applications. | A published precedent for stitched package graphs. |
| Møller, Nielsen, Torp, "Detecting locations in JavaScript programs affected by breaking library changes", OOPSLA 2020, doi:10.1145/3428255 | Access paths with high and low confidence. All high-confidence results were true. | Precedent for two tiers where the upper one is never wrong, and for boundary assumptions (option 2). |
| Chakraborty, Gnanakumar, Sridharan, Møller, "Indirection-Bounded Call Graph Analysis", ECOOP 2024, doi:10.4230/LIPIcs.ECOOP.2024.10 | Bounds the levels of indirection resolved. About 96% of true edges need a bound of 2 or less. | A deterministic budget, and indirection depth as a confidence score (stage 3). |
| Feldthaus, Schäfer, Sridharan, Dolby, Tip, "Efficient construction of approximate call graphs for JavaScript IDE services", ICSE 2013, doi:10.1109/ICSE.2013.6606621 (ACG) | Field-based: one location per property name. Precision 66% or more, recall 85% or more on 10 web applications. Imprecision comes from properties with the same name. | It argues against an arity filter. Its pessimistic variant is a model for sites that say they are incomplete. ACG does not parse this bench's packages. |
| Sridharan, Dolby, Chandra, Schäfer, Tip, "Correlation Tracking for Points-To Analysis of JavaScript", ECOOP 2012, doi:10.1007/978-3-642-31057-7_20 | Finds `dst[k] = src[k]` with one `k` and analyses it once per property name. | The cheap exact rule for copy loops and mixins: copy field by field. It applies to computed keys with a known key set (17 tune edges). |
| Andreasen, Møller, "Determinacy in static analysis for jQuery", OOPSLA 2014, doi:10.1145/2660193.2660214; Schäfer et al., "Dynamic determinacy analysis", PLDI 2013, doi:10.1145/2491956.2462168; Jensen, Møller, Thiemann, "Type Analysis for JavaScript", SAS 2009, doi:10.1007/978-3-642-03237-0_17 (TAJS) | Context and path sensitivity where a value is the same on every run. Shown on small programs. | Too costly as a default. The idea of cloning only where a value is determinate supports option 5. |
| Chakraborty, Olivares, Sridharan, Hassanshahi, "Automatic Root Cause Quantification for Missing Edges in JavaScript Call Graphs", ECOOP 2022, doi:10.4230/LIPIcs.ECOOP.2022.3 | With built-ins modelled, dynamic property access is 70% of missed edges in the optimistic ACG. The second cause changes with the framework. | The miss profile depends on the program. It supports reading the held-out gap as a mix effect. |
| Antal et al., "Static JavaScript Call Graphs: A Comparative Study", SCAM 2018, doi:10.1109/SCAM.2018.00028; Antal et al., "Is JavaScript Call Graph Extraction Solved Yet?", IEEE Access 2023, doi:10.1109/ACCESS.2023.3255984 | Five static tools compared. The union of tools has recall 94% and precision 53% on SunSpider. On Node modules only ACG ran, with precision at most 34%. | Merging answers raises recall and destroys precision: keep tiers apart. Test-driven ground truth has a recall ceiling. |
| Feldthaus, Møller, "Semi-automatic rename refactoring for JavaScript", OOPSLA 2013, doi:10.1145/2509136.2509520; Madsen, Livshits, Fanning, "Practical static analysis of JavaScript applications in the presence of frameworks and libraries", FSE 2013, doi:10.1145/2491411.2491417 | Group property accesses by the receiver they share; infer an unknown object from the properties used on it. | The only published basis for narrowing by receiver. No call-graph precision numbers. It would narrow `cmd.name()` (commander: 17 unobserved targets) but not zod. |
| Utture et al., "Striking a Balance: Pruning False-Positives from Static Call Graphs", ICSE 2022, doi:10.1145/3510003.3510166 | A learned pruner for Java call graphs. | Use a learned score to order review (stage 3). Pruning removes true edges. |

Not verified in the papers themselves: the SCAM 2018 per-tool numbers, and the headline numbers of the determinacy and correlation-tracking papers. No paper was found that measures an arity filter for JavaScript.

### 8. What this report did not measure

- Options 3 and 5 are not prototyped. Their gains are upper bounds from the dumps.
- The typed plan was not run. The committed baseline has it at 76.7% exact + conservative.
- Instruction counts.
- The effect of options 1 and 2 on composition (stitched against whole). Option 2 needs it by design.
