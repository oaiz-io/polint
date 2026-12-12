# polint 0.6.0 against the full vision, and the milestones to get there

Date: 2026-12-12. Engine: polint 0.6.0 (`e04d0673`, `origin/main`).
Host: `hermes-ax102`, 32 CPUs, shared. Load ranged from 8 to 282 during the runs. `perf` is blocked, so cost is given as CPU seconds and peak RSS from `/usr/bin/time`.

This is a research report. It changes no engine code. One throwaway engine build was made outside the repository to test one Go cause (appendix A). It is not in this branch.

**Revision 2 (same day), on the owner's direction: TypeScript first.** The code polint must analyse is TypeScript/JavaScript:

- the apps that customers build and run on OAIZ: React front ends and Node/Bun back ends on the OAIZ app SDK, which OAIZ scans and maintains;
- OAIZ's own TS code.

This revision measures that code, re-ranks the gaps and rewrites the milestones TS-first. Go is one milestone, at the end. The Go measurements of revision 1 stay, as background, in appendix A.

## TL;DR

1. **Corpus.** Three real customer apps found on this machine (Vite + React + react-router + react-query, two on `@oaiz/sdk`), the OAIZ app starter that new customer apps are built from, and the OAIZ web app (3,627 files). The JS bench supplies the accuracy numbers. The repository is public, so the customer apps are named A, B and C here, and only counts are given.
2. **TS data flow gives a false "clean" answer.**
   - On every app, `DataFlow::flows` answers "0 flows, complete, no unknowns", but polint has no TS flow program at all (`flow_queries.rs:24` answers Go only). At the same time, `RuleCtx::completeness()` says the `dataflow` capability is `Degraded` or `BudgetExceeded`.
   - The TS L4 probes pass 5/10, and 4 of 20 must-not-report cases report.
   - On the web app, a rule that requests `DataFlow` did not finish in 31 minutes (13.3 GB).
3. **Calls into packages are not in the call graph.** On all five apps, 0 call edges end at a package export.
   - The apps are checked in without `node_modules`. Calls to `@oaiz/sdk` (`client.from` at 41 sites, `client.auth.*` at 14, `client.rpc` at 7), to React hooks, to react-query, to the router and to `fetch` produce no edge.
   - From 11% to 56% of an app's edges end at an unresolved symbol (56% on the web app).
   - A rule about how an app uses the SDK cannot be written on `CallGraph` today.
4. **The call graph on app code is mostly name-based, and its accuracy on app code is unmeasured.**
   - Only 7% to 58% of call sites have an exact edge.
   - On the web app, 72% of edges are resolved from names (`SetupAware/Syntactic`).
   - MIR lowering reports everyday syntax as unsupported: `for-of`, `switch`, `try`, optional chaining, spread, `break`/`continue`, `do while`, class expressions, dynamic `import()`, JSX callback scheduling.
   - The bench, which is library code: held-out exact recall 42.3% (+10.0 against v0.5.9), tune exact + conservative precision 60.6% (−7.4), 0 wrong exact targets, 8 express edges lost.
5. **Warm runs give no reuse on a large TS app.** Web app, call graph only: cold 260 s, warm 269 s, edit 240 s, 9.6 GB. The small customer apps are cheap: 1.1 to 2.6 s and under 0.35 GB.
6. **Types add almost nothing today, and new apps cannot get them.**
   - The app starter and customer app C use TypeScript 7. The sidecar refuses TypeScript 7 because it has no stable programmatic API before 7.1.
   - On the TypeScript 5 apps, types add 1 edge and cost 2.6 to 3.1 times the CPU of a cold run.
   - On the bench, types add +0.3 points of recall.
7. **What OAIZ needs to store per app is reachable only by tests.** The package-graph export, the stitch and the correction layer are test-only, and so is the SQLite store. That breaks "No Side Engines".
8. **Recommended first milestone: M1 "App call graph you can trust", one PR.**
   - Calls into packages become named edges, through SDK, React, router, react-query and `fetch` models stored as data.
   - The MIR lowering gaps that app code hits are closed.
   - TS data flow says "not answered" instead of "clean".
   - The JS bench gets an app lane: app tests run under the call recorder.

## 1. Method and data

| What | How | Data file |
|---|---|---|
| TS apps | `polint check` with a census rule (`Functions` + `CallGraph` + `DataFlow`, one info diagnostic with counts). The web app was also run with a call-graph-only rule. Runs: cold, warm, one-file edit; no types and with TypeScript 5.9.3. `POLINT_JOBS=4`. | [`data/ts-apps.json`](data/ts-apps.json), [`data/ts-probe/`](data/ts-probe/) |
| JS/TS call graph | `bench.py compare --base v0.5.9 --runs 1` with TypeScript 5.9.3, 15 packages, no-types and typed plans | [`data/js-bench-vs-0.5.9/compare.md`](data/js-bench-vs-0.5.9/compare.md) |
| Probes and taint corpus | `cargo test -p polint --lib -- capability_probe_certification_rollup taint_corpus_meets_its_precision_and_recall_gate` | [`data/probes-and-taint-corpus.log`](data/probes-and-taint-corpus.log) |
| OAIZ Go (background) | appendix A | [`data/oaiz-deep-go-views.json`](data/oaiz-deep-go-views.json), [`data/oaiz-rule-census.json`](data/oaiz-rule-census.json), [`data/probe-pack/`](data/probe-pack/) |
| Code state | reading the code at `e04d0673` | – |

The TS corpus:

| App | What it is | TS/JS files in scope | TypeScript |
|---|---|---|---|
| App starter | OAIZ's template for customer apps (Vite, React, `@oaiz/sdk`, the app kit) | 67 | 7 |
| Customer app A | Vite, React, react-router, react-query, `@oaiz/sdk` | 110 | 5.9 |
| Customer app B | Vite, React, react-router, react-query | 55 | 5.9 |
| Customer app C | Vite, React, react-query, `@oaiz/sdk` | 207 | 7 |
| OAIZ web app | `apps/web-app` at OAIZ `f5a0fec5cd` | 3,627 | catalog |

Decisions and limits of the method:

- **No customer app here has a Node or Bun back end.** Their only server files are test fixtures. So the server and route side of the brief is not measured. The OAIZ "Customer Apps Security" work (an app standard and stored facts per app) is not on this machine. This report uses only the brief's description of it.
- **None of the checkouts has `node_modules`.** This is how the apps are stored, and it is the input OAIZ scans.
- **Nothing measures whether the app edges are right.** There is no recorded oracle for app code. Counts of edges and tiers show coverage and claimed precision, not accuracy.
- **Each measurement is one run on a loaded host.** Wall time moves with load; compare CPU seconds and RSS.
- **The bench ± column is against v0.5.9, not the merge-base.** The merge-base is this branch's engine, so every ± would be 0.

## 2. Measured state for TypeScript

### 2.1 TS apps

No types. One cold run each. For the web app, the numbers come from the call-graph-only rule.

| Measure | Starter | App A | App B | App C | Web app |
|---|---|---|---|---|---|
| Functions | 517 | 939 | 591 | 1,658 | 58,186 |
| Calls inside functions (`Functions::calls`) | 707 | 1,431 | 1,110 | 2,571 | 132,086 |
| Call sites with at least one edge | 464 | 1,005 | 1,020 | 1,948 | 118,847 |
| Call sites with an exact edge | 49 | 366 | 640 | 515 | 25,843 |
| Exact sites per call (approximate) | 7% | 26% | 58% | 20% | 20% |
| Edges | 465 | 1,090 | 1,020 | 2,034 | 120,760 |
| Edges resolved from names (`*/Syntactic`) | 82% | 41% | 20% | 63% | 72% |
| Edges to an unresolved symbol | 33% | 17% | 11% | 30% | 56% |
| Edges to a package export (`External`) | 0 | 0 | 0 | 0 | 0 |
| `DataFlow::flows` answer | 0 flows, complete, no unknowns | same | same | same | did not finish |
| `dataflow` completeness from `RuleCtx` | Degraded | BudgetExceeded | BudgetExceeded | BudgetExceeded | – |
| Cold wall / CPU s | 13.7 / 39.0 (includes rule-host build) | 1.7 / 2.3 | 2.0 / 2.4 | 2.6 / 3.5 | 260 / 227 |
| Warm wall / CPU s | 0.6 / 0.7 | 1.1 / 1.3 | 1.2 / 1.3 | 1.8 / 2.1 | 269 / 220 |
| One-file edit wall / CPU s | 0.7 / 0.8 | 1.2 / 1.4 | 1.2 / 1.3 | 2.0 / 2.4 | 240 / 220 |
| Peak RSS | 0.14 GB warm | 0.25 GB | 0.19 GB | 0.34 GB | 9.6 GB |

"Exact sites per call" divides sites with an exact edge by calls inside functions. Calls at module top level are not in the denominator, so this is a rough ratio, not a recall.

Notes:

- **Web app with a `DataFlow` parameter:** killed after 31 minutes wall and 18.4 CPU minutes, at 13.3 GB. The engine had finished its analysis, and the rule host was waiting on the data-flow queries. That cause is read from the process state, not proven.
- **Why the customer apps report `BudgetExceeded`:** the control-flow dominance ceiling (250,000 pairs) is reached on apps of 55 to 207 files. That marks `call_graph` and `dataflow` as `BudgetExceeded`, even though the call graph does not read the full dominance relation. This should be checked; it may be a false alarm.
- **Degradation reasons on the starter and the web app:** `module_graph: not_found` (imports that do not resolve without `node_modules`); `refined_calls`: dynamic property, missing import resolution, escaped object, inward parameter or `this`, `call/apply/bind`, dynamic import; and the MIR constructs listed in the TL;DR.
- **How the apps call the SDK** (starter and apps A to C together): `client.from(` 41 sites, `client.auth.getUser/signIn/signOut/getSession(` 14, `client.rpc(` 7, `client.events.publish(` 2. `fetch(` appears in 9 app files and in 81 web-app files.
- **Imports by package** (customer apps): `react` (163), `react-router-dom` (48), `@tanstack/react-query` (27), `@oaiz/sdk` (13), `lucide-react`, Radix UI. The `@/…` path alias is the most common import of all.

With TypeScript 5.9.3 (apps A and B only; the others need TypeScript 7):

| App | Change in edges | Cold wall / CPU s | Warm wall / CPU s |
|---|---|---|---|
| A | +1 `Conservative/TypeHierarchy`, −1 `Heuristic/Syntactic` | 14.4 / 7.1 (no types: 1.7 / 2.3) | 4.3 / 2.5 |
| B | none | 7.1 / 6.4 (no types: 2.0 / 2.4) | 2.5 / 2.3 |

### 2.2 JS/TS call graph on the bench (standard table, ± against v0.5.9)

Pooled rows. The per-package rows are in [`compare.md`](data/js-bench-vs-0.5.9/compare.md).

| Set | Plan | Tier | Recall | ± | Precision | ± | F1 | ± |
|---|---|---|---|---|---|---|---|---|
| tune | no types | exact | 63.9% | +16.4 | 100.0% | +0.0 | 78.0% | +13.6 |
| tune | no types | exact + conservative | 92.1% | +17.2 | 60.6% | **−7.4** | 73.1% | +1.8 |
| tune | no types | all | 93.6% | +0.3 | 43.0% | +27.6 | 58.9% | +32.4 |
| held-out | no types | exact | 42.3% | +10.0 | 100.0% | +0.0 | 59.4% | +10.7 |
| held-out | no types | exact + conservative | 92.4% | +4.4 | 92.0% | **−0.9** | 92.2% | +1.8 |
| held-out | no types | all | 92.4% | +1.1 | 92.0% | +0.1 | 92.2% | +0.6 |
| tune | with types | exact + conservative | 92.4% | +15.7 | 60.6% | **−7.9** | 73.2% | +0.8 |
| held-out | with types | exact + conservative | 92.5% | +3.6 | 91.9% | **−0.9** | 92.2% | +1.4 |

Other results of the same run:

- **Wrong exact targets:** 0 (v0.5.9: 0).
- **Edges lost:** 8, all on express, in both plans: `this.get('view')`, `'view engine'`, `'views'`, `'env'` → `lib/application.js:472`. Not explained here.
- **Heuristic edges (no types):** tune 49,644 → 7,531; held-out 334 → 4.
- **CPU, no types:** zod 11.41 → 3.94 s; async 6.36 → 0.84 s.

Reading:

- The tune precision loss is zod (43.0%, −42.4). Turning off the old walker moved 426 zod edges from the heuristic tier into the conservative tier, and three zod sites hold 127 of its 132 unobserved targets (`ITERATION-2-RESEARCH.md`).
- The bench is 15 npm libraries. None is a React app, so it says nothing about JSX, hooks or app-kit code.

### 2.3 TS data flow: probes

| Suite | TypeScript | Go (for comparison) |
|---|---|---|
| L1 / L2 / L3 probes (positives, twins) | 4/4, 4/4 · 5/5, 5/5 · 6/6, 7/7 | same |
| L4 probes (seed set) | **5/10, 16/20** | 10/10, 20/20 |
| Taint corpus | **none** | 53 cases, precision 94.6%, recall 100% |

TS L4 failures:

- 5 positives not reported: helper taint `flow-01` to `flow-04`, and `refined-10`.
- 4 twins reported that must not be: unrealizable paths `flow-05` and `refined-09`, and dynamically unreachable `reach-06` and `reach-08`.

TS data flow today goes through `FlowQuery` / `forbidden`, a bounded value-flow search (default depth 8, `sdk/policy.rs:588`). The summary solver with access paths and models (`analysis_neutral/taint/`) is language-neutral. Only Go lowers into it today (`go/flow.rs`).

## 3. Re-score: levels L2 to L6, TypeScript first

"Measured" means a number from this report or a named committed report. "Unmeasured" means the code exists and nothing measures it.

| Level | TS/JS | Go (background) |
|---|---|---|
| L2 names and types | Oxc symbols and references, resolved imports and module graph; TypeScript checker sidecar for TS 4 to 6. **Certified by probes (5/5).** On apps without `node_modules`, package imports do not resolve (`module_graph: not_found`). TypeScript 7 gets no types. | Certified by probes. Fails on Go 1.27 modules (appendix A). |
| L3 one function | MIR, CFG, dominance, six local domains, predicates bound. **Certified by probes (6/6, 7/7)**, but on app code MIR reports `for-of`, `switch`, `try`, optional chaining, spread, `break`/`continue`, `do while`, class expressions and JSX callback scheduling as unsupported. | Certified by probes. |
| L4 across functions | Call graph with exact and conservative tiers. **Measured on the bench (section 2.2); unmeasured on app code.** Data flow: a bounded search only; `DataFlow::flows` answers nothing and says it is complete. **Partial: probes 5/10, 16/20; no corpus.** | Near-certified: summary taint, probes 10/10, corpus 94.6% / 100%. |
| L5 heap and selective sensitivity | Field-sensitive Andersen; closure-factory copies (#171, async precision +6.6); package graphs with stitch, **test-only**. No L5 probes. | VTA, access paths. |
| L6 feasibility | Absent. | Absent. |

## 4. Re-score: axes A to G, for TypeScript

The grades use the 0 to 3 scale of `research/strategy/01-capability-ladder.md` §3.

| Axis | 2026-09 | 0.6.0, TS | Evidence |
|---|---|---|---|
| A. Honesty | 2 | **2** | Every edge has a tier, and `RuleCtx::completeness()` gives reasons. But TS `DataFlow::flows` claims "complete" with no TS program, and a CFG dominance ceiling marks `call_graph` `BudgetExceeded` on every customer app. (Go would grade 3.) |
| B. Scale | 1 | **1** | Call graph on a 3,627-file app: 260 s, 9.6 GB. Data flow on the same app did not finish in 31 minutes. Small apps take 1 to 3 s. |
| C. Latency | 1 | **1** | Web app warm 269 s = cold. Small apps are 1 to 2 s warm because they are small. The SQLite store is test-only. |
| D. Framework models | 1 | **1** | Built-in platform model (`crates/polint/models/platform/javascript.toml`) and hard-coded recognizers (express, fastify, next, nest and others). No models for React, react-router, react-query, `@oaiz/sdk` or `fetch`. Repo adaptation models load from `.polint/models` but are not documented for users. (Go: 2.) |
| E. Evidence | 2 | **1 to 2** | `evidence_v1` paths on `forbidden` results; edge tier and algorithm. With no TS flows, there is little to show. |
| F. Authoring | 3 | **3** | Typed rules, a thin SDK (a pack builds in 10.2 s), `new-rule` templates for TS data-flow policies. The views do not yet answer the questions those templates ask on apps. |
| G. Measurement | 1 | **2** | Bench with tiers, held-out set and outside tools; probes. Missing: an app lane, a TS taint corpus, a measured models delta. |

**Placement for TS/JS:** certified L3; L4 for the call graph on libraries but unmeasured on apps; L4 data flow missing; partial L5 in tests only; no L6. Today the engine answers "who calls this function in my app" with name-based edges. It does not answer "where does this SDK call or user value go".

## 5. Old plan items: status

Status words:

- **done**: in code and reachable by users;
- **partly**;
- **test-only**: in code, reachable only by tests or the bench;
- **open**;
- **obsolete**: replaced by a later decision; the replacement is named.

M-numbers refer to section 7.

| Item | Source | Status | Evidence or replacement |
|---|---|---|---|
| PR 1–4, 6–11, 17: kernel, provenance, eval harness, snapshots and keys, manifests and `polint test`, semantic index, module topology, MIR, CFG, direct calls, type/value/alias substrate | `research/ROADMAP.md` 22-PR list | done | Phases 20 to 36. The unchecked boxes are stale. |
| PR 5 SQLite store | 22-PR list | test-only | `analysis_kernel/store/mod.rs:7-10`. Persistence ships as the binary layer cache (#171). Reaches users in M5. |
| PR 12 abstract domains | 22-PR list | partly | Six local domains; no interprocedural lifting |
| PR 13 summaries | 22-PR list | partly | Go: taint summaries with access paths. TS/JS: whole-parameter summaries (M2). |
| PR 14 demand queries, SCC cache | 22-PR list | partly | `analysis_neutral/demand`; no persisted summaries (M5) |
| PR 15 extension sink | 22-PR list | partly | Host side only (M3) |
| PR 16 entrypoints | 22-PR list | partly for TS/JS, done for Go | TS recognizers are hard-coded; no React or SDK models (M1, M3) |
| PR 18 refined call providers | 22-PR list | obsolete | One `CallGraph` view with tiers (#156, #167) |
| PR 19 data flow | 22-PR list | partly for TS/JS, done for Go | `DataFlow::flows` is Go only (M2) |
| PR 20 slicing and evidence | 22-PR list | evidence done; slicing test-only | – |
| PR 21 benchmark adapters, gates | 22-PR list | done; gates obsolete | Owner rule 2026-12-03: no gates, no fixed targets |
| PR 22 public SDK views | 22-PR list | done; `Effects` open | – |
| Stage 0: oracle gate, probe suite, completeness accessor, bound predicates | strategy 03 | done | #109, #111, #112 |
| Stage 0: taint corpus v0 | strategy 03 | partly | 53 Go cases; no TS (M2) |
| Stage 0: scale root cause | strategy 03 | done for excalidraw; open for TS apps | 9.6 GB web app (M5) |
| Stage 0: Phase 65 close | strategy 03 | obsolete | Store disabled in production |
| Stage 1: TS type sidecar | strategy 03 | done, small effect, no TS 7 | #121; +0.3 points on the bench, +1 edge on apps (M7) |
| Stage 1: IFDS tabulation; access-path summaries | strategy 03 | done for Go; open for TS/JS | M2 |
| Stage 1: models as data v1 | strategy 03 | done for Go; open for TS/JS | M1 built-in, M3 user surface |
| Stage 1: Phase 66 ingest | strategy 03 | obsolete | The stored unit is the package graph |
| Stage 1: taint corpus v1 | strategy 03 | partly | Go only (M2) |
| Stage 2: summary manifests, frontier, warm review | strategy 03 | open | M5 |
| Stage 2: dependency package summaries | strategy 03 | test-only | Export and stitch have no non-test caller (`ts/points_to/package_graph/stitch.rs:148`) (M4) |
| Stage 2: internal query engine | strategy 03 | obsolete | "No Side Engines": queries are view methods |
| Stage 2: runtime envelope | strategy 03 | partly | Budgets and deadlines reported; no memory ceiling; TS data flow on the web app runs unbounded in practice (M2) |
| Stage 3: parallel SCC closure and solver | strategy 03 | partly | #171 |
| Stage 3: `polint graph` CLI | strategy 03 | open | M6 |
| Stage 3: thin-SDK rule host | strategy 03 | done | #171; 10.2 s pack build |
| Stage 3: grafana envelope; lexical search | strategy 03 | open; obsolete | – |
| Stage 4: selective object sensitivity | strategy 03 | partly | Closure-factory copies (#171) (M7) |
| Stage 4: VTA-grade Go narrowing | strategy 03 | done, unmeasured | Appendix A |
| Stage 4: IDE lifting, typestate, `Effects`, agent-authored models and extension CLI | strategy 03 | open | M3, M7 |
| Stage 5: feasibility, review mode, differential publication, mutation suite, cross-language boundary | strategy 03 | open | M7 |
| Phases 65, 66, 68, 70 | `.planning` v2.0 | obsolete | Store off in production; "No Side Engines"; cut |
| Phase 67 summary persistence, frontier, warm review | `.planning` v2.0 | open | M5 |
| Phase 69 public `polint graph` | `.planning` v2.0 | open | M6 |
| Phase 71 recovery, pruning, scale gates | `.planning` v2.0 | partly | Layer-cache orphan GC (#171); the rest is in M5 |
| Phases 72–77 package-graph iteration 1 and types in the solver | `.planning` v2.1 | done | #156, #160, #167 |
| Phase 78 package graph v0 and stitch | `.planning` v2.1 | test-only | M4 |
| Phase 79 correction layer | `.planning` v2.1 | test-only | M4, M5 |

## 6. The largest gaps, ranked by value to agents writing rules for TS apps

| Rank | Gap | Measured | Why it ranks here |
|---|---|---|---|
| 1 | **Calls into packages are invisible** | 0 package-export edges on five apps; 11–56% of edges end at an unresolved symbol; SDK, React, react-query, router and `fetch` calls have no edge | An app policy is almost always about the SDK, the network or the framework: "read data only through `useRows`", "no `fetch` to other hosts", "sign-in before `client.from`". None of these can be written on `CallGraph` today. |
| 2 | **TS data flow is missing and claims to be complete** | `flows`: 0 flows, complete; L4 TS probes 5/10, 16/20; web app did not finish in 31 min | Security work on customer apps needs source-to-sink questions. A false "clean" is the worst answer an engine can give, by the repository's own rule. |
| 3 | **App code is resolved by name, through lowering gaps, and nothing measures it** | Exact sites per call 7–58%; 72% name-based edges on the web app; 10 everyday constructs unsupported in MIR; no app lane | Rules choose a tier. If app code rarely gets exact edges, exact-tier rules miss, and nobody can see how much. |
| 4 | **No framework or SDK models for TS, and no user surface for them** | No React, router, react-query, `@oaiz/sdk` or `fetch` models; repo models undocumented | The SDK is OAIZ's own. A model of it serves every customer app, and agents need to add models for each app's wrappers. |
| 5 | **Dependencies and stored per-app facts are test-only** | Export, stitch and correction layer reachable from tests only; apps have no `node_modules` | OAIZ wants stored polint facts per app. A package graph per dependency version also turns "unresolved symbol" into real edges. |
| 6 | **No warm reuse on a large TS app** | Web app warm 269 s = cold; edit 240 s; 9.6 GB | Blocks deep rules on OAIZ's own front end in CI and the edit loop. Small customer apps are not affected. |
| 7 | **No graph queries for agents** | No `polint graph` | An agent cannot ask "what calls `client.rpc`" before it writes a rule. |
| 8 | **Types: no TS 7, little gain on TS 5 without `node_modules`** | +1 edge on apps, +0.3 points on the bench, 2.6–3.1 times cold CPU; starter on TS 7 | Types become worth more after M4, when `.d.ts` files come from stitched package graphs. |
| 9 | **Precision (L5, L6)** | Tune conservative precision 60.6% (zod 43%, underscore 50.1%); 8 lost express edges | Matters after reach and data flow. |
| 10 | **Go deep views** | Appendix A | OAIZ's backend rules need them, but the owner's priority is TS. |

## 7. Milestones for the Linear project "polint: full vision"

In dependency order. M1 to M7 are TypeScript milestones; M8 is Go. No issues, no dates, no targets. The rule for every milestone: maximise its measurement, with no regression in precision, recall or speed on the existing suites (JS bench per package and tier, held-out set, probes, taint corpora, app cost) and 0 wrong exact targets.

No Go item is a hard prerequisite for a TS goal. The summary taint solver is language-neutral (`analysis_neutral/taint/`); TS needs its own lowering into it, not anything from the Go frontend.

| # | Name | Goal (what a user can do after it) | Measurement | Depends on | Main risk |
|---|---|---|---|---|---|
| M1 | **App call graph you can trust** | Write a rule about what an app's code calls, including `@oaiz/sdk`, React hooks and JSX handlers, react-query, the router and `fetch`, on an app checked in without `node_modules`, and read a tier on every edge. A TS data-flow question says it was not answered instead of "clean". | New app lane in the JS bench: app tests under the call recorder, recall and precision per tier. Per app: call sites with an edge, sites with an exact edge, edges to unresolved symbols, edges to named package exports. Bench per package and tier; app cost. | none | The recorder sees less of browser apps (vitest + jsdom); a lane of few apps invites tuning, so keep a held-out half |
| M2 | **TS/JS data flow on the summary solver** | Ask `DataFlow::flows` about an app: user input to `client.rpc`/`client.from` filters, to `dangerouslySetInnerHTML`, to a `fetch` URL; secrets into the client bundle. Get paths and unknowns, on a 3,600-file app, in check time. | L4 TS probes (5/10, 16/20 today); a new app-shaped TS taint corpus with a held-out half, P and R; data-flow time and RSS on the web app (did not finish in 31 min); bench unchanged | M1 (edges and models into the SDK) | JS dynamic code makes summaries imprecise; unrealizable paths |
| M3 | **App models as data** | An app team or an agent describes the app's SDK wrappers, routes (react-router, Node/Bun servers), sources, sinks and sanitizers in `.polint/models/*.toml` for TS, validated, and sees what the model added. | Default-versus-extended delta on the held-out app lane and taint corpus; routes found per app; model validation diagnostics | M1, M2 | Agent-written models overfit; the held-out split must stay untouched |
| M4 | **Dependencies analysed once, and stored app facts** | Each npm package version, `@oaiz/sdk` first, is analysed once into a package graph with flow summaries, stored, and stitched into an app's run. OAIZ can store an app's graph and facts, with recorded corrections beside them. | Edges to unresolved symbols per app; whole-tree recall; composition test (stitched = whole); stitch cost; stored size per MB (3.4 MB/MB in iteration 1); stale-correction count | M2 (graphs carry flow summaries), M3 (models ship with graphs) | Size; stable identity across versions; apps arrive without `node_modules`, so the stored graphs must come from outside the run |
| M5 | **Warm runs proportional to the change on a large TS app** | Keep deep rules on for OAIZ's web app in CI and in the edit loop: an edit recomputes the changed package and what depends on its summaries. | Web-app warm and one-file-edit wall, CPU and RSS (269 s, 240 s, 9.6 GB today); recompute-set size; cold and warm output byte-identical | M4 (the package graph is the stored unit) | Stale reuse gives wrong results |
| M6 | **Agents query the app graph** | Ask `polint graph callers/callees/paths/flows` from the shell, with the same answers as the SDK views, before writing a rule. The generated skill text leads to typed views. | Answer parity with the views; warm latency on the web app; agent trials (port a regex rule to views, count iterations) | M5 | A public CLI contract that must stay supportable |
| M7 | **TS precision: current types and selective sensitivity** | Exact-tier rules on callback-heavy code, with types from TypeScript 7 (once it has an API) and from stitched `.d.ts`, object sensitivity where fan-in is high, and path feasibility for guards. Publish the numbers against Jelly, CodeQL and Semgrep on public apps. | Conservative precision per bench package (zod 43%, underscore 50.1%) and on the app lane; typed-plan delta; L5/L6 probes (new); differential tables | M2, M4 | TypeScript 7 API timing (unverified); cost |
| M8 | **Go: current toolchains and deep Go views** | Write OAIZ backend rules on `Routes`, `CallGraph` and Go `DataFlow` on Go 1.27, in normal check time. | Go packages loaded on OAIZ (0 of ~5,265 today); deep Go cost on OAIZ (48.8 s cold, 21–30 s warm, 4.9 GB with the fix); ported-rule agreement with OAIZ's regex rules | none (independent; the `x/tools` fix can ship any time) | Whole-program Go load cost |

## 8. Recommended first milestone: M1 as one PR

**Why M1 first.** Every TS goal after it needs edges into the SDK and the framework, and needs an honest answer where there are none. Today all five apps get 0 package edges and a false "clean" from data flow. M1 also adds the app lane, which every later milestone uses to show it did not regress app code.

**Scope of the PR** (one PR, not stacked):

1. **Honest TS data flow.** When TS/JS files are in scope and there is no TS flow program, `DataFlow::flows` returns the existing `FlowUnknown::NoProgram`, and `FlowAnswer::is_complete()` is false. Check whether a control-flow dominance ceiling should mark `call_graph` and `dataflow` `BudgetExceeded`, and fix the label if the call graph does not depend on it. Additions only; no SDK item changes shape.
2. **Calls into packages are named edges.** A call whose callee is an import from a bare specifier (`@oaiz/sdk`, `react`, `@tanstack/react-query`, `react-router-dom`) gets `CallGraphCallee::External("<package>#<export>")`, even with no `node_modules`. Its tier says it is resolved from the import. Built-in package models, as data beside `crates/polint/models/platform/javascript.toml`, add:
   - `@oaiz/sdk`: `createClient` returns a client; `client.from/rpc/auth.*/events.publish` are named edges;
   - React: callbacks passed to `useEffect`, `useCallback`, `useMemo` and JSX event props are called;
   - react-query: `queryFn` and `mutationFn` are called;
   - the router: `element` and `loader` are reached;
   - `fetch` as a platform function.
3. **Close the lowering gaps that app code hits:** `for-of`, `switch`, `try`, optional chaining, spread, `break`/`continue`, `do while`, class expressions, dynamic `import()`, JSX callback scheduling. Each gets construct cases in the bench (`tests/js-analysis-bench/constructs/`).
4. **App lane in the JS bench.**
   - Committed part: 3 to 5 public Vite + React + TS apps, pinned, with calls recorded from their own tests by the existing recorder. Split into tune and held-out.
   - Private part: the same command, run on local app checkouts (the starter, customer apps, the web app). It prints pooled numbers only and commits nothing, because the polint repository is public.
5. **Explain or fix the 8 lost express edges.**
6. **One temp-repo test per new model,** shaped like an outside user (public SDK imports, `polint check --format json`). Docs: `docs/facts/call-graph.md` lists the new external edges and models and their limits.

**The measurement it moves:**

- app-lane recall and precision per tier (new);
- per app: package-export edges (0 today), edges to unresolved symbols (11–56%), sites with an exact edge (7–58% of calls);
- `flows` honesty on TS (a false "complete" today).

**What it must not regress:**

- the JS bench, per package and tier, tune and held-out (Recall, Precision, F1);
- 0 wrong exact targets;
- probes (TS L4 seed as it is, or better);
- the Go taint corpus;
- bench CPU;
- app cold and warm cost (1.1 to 2.6 s on customer apps; 260 s on the web app);
- thin-SDK pack build time (10.2 s).

## 9. Decisions made in this report

The task said not to ask questions. These are the choices made, and why.

1. **Corpus: three customer apps, the starter and the web app.** They are the real TS code that OAIZ runs and scans. `sdks/oaiz/ts` was left out because it is mostly generated client code. No app with a Node or Bun back end was found.
2. **Customer apps are anonymised.** The polint repository is public.
3. **No `node_modules`.** The apps are stored and scanned without them. M4 handles dependencies.
4. **The web app was run with a call-graph-only rule as well,** after the data-flow rule did not finish. This separates call-graph cost from data-flow cost.
5. **The ± column is against v0.5.9,** because the merge-base is this engine.
6. **"Done" means reachable by a rule or the CLI.** Code reachable only from tests is "test-only" ("No Side Engines").
7. **Calls into packages rank above data flow.** Data flow on apps needs the SDK and framework edges first, and app policies are mostly about those calls.
8. **Types rank low for now.** They add +1 edge on apps and +0.3 points on the bench. Their value returns with stitched `.d.ts` (M4) and TypeScript 7 (M7).
9. **Go is one milestone, at the end.** No TS goal depends on it. The `x/tools` fix is small and can ship whenever someone chooses.

## 10. What was not checked

- Whether the app edges are correct. There is no oracle for app code; M1 adds one.
- Node and Bun back ends of customer apps: none found locally.
- The "Customer Apps Security" plan and the app standard: not on this machine.
- Why the web-app data-flow rule did not finish. The cause, waiting on data-flow queries, is inferred from process state.
- Why the 8 express edges were lost.
- Whether `@oaiz/sdk` is published on the public npm registry. Not verified; the npm cache was not readable.
- TypeScript 7 programmatic API timing.
- `make bench-run`, `make eval-gate`, and the full test suite.

## Appendix A. Go, measured in revision 1 (background)

**OAIZ's rules.** OAIZ runs 35 rules (pinned to polint 0.5.0) and none asks for a semantic view.

- They take 49 `SourceFiles` parameters and use 58 regexes.
- A 1,745-line hand-written Go scanner re-derives functions, structs, routes, calls and imports.
- Data: [`data/oaiz-rule-census.json`](data/oaiz-rule-census.json).

**Deep Go views on OAIZ's backend** (`core/**/*.go`, 4,116 files, Go 1.27.4). Data: [`data/oaiz-deep-go-views.json`](data/oaiz-deep-go-views.json).

| Run | Wall s | CPU s | Peak RSS | Result |
|---|---|---|---|---|
| 0.6.0 as released | 19.7 | 35.2 | 3.3 GB | 5,265 `GoPackagesLoadFailed`: the sidecar pins `golang.org/x/tools v0.49.0`, which cannot read Go 1.27 export data (version 5) |
| Throwaway build, `x/tools v0.53.0`, first run | 145.5 | 660.2 | 3.7 GB | Timed out at the 120 s default (`go/process_runner.rs:11`) |
| Same, timeout raised, empty cache | 48.8 | 145.0 | 4.9 GB | 30,163 functions; 515 routes (gin 442, Watermill 51, net/http 22); 489/515 handlers resolved; 201,051 edges (`Exact/Static` 146,546, VTA 33,901, CHA 16,603) |
| Same, warm / one-file edit | 20.6–29.7 / 30.2–49.3 | 27.7–36.3 / 39.7–46.7 | 4.9 GB | Same answer |

`x/tools v0.53.0` needs Go 1.26 or later, so the supported-Go statement and CI's Go version must change with it.

**Go accuracy suites:**

- L4 Go probes: 10/10 positives, 20/20 twins.
- Go taint corpus: 53 cases, precision 94.6%, recall 100%.
- These suites were written beside the solver, so they serve as regression nets.

Go real-repository accuracy is unmeasured.

**Thin-SDK rule-host build.** A rule pack builds in 10.2 s wall, 29.6 CPU-s and 0.59 GB, from an empty target dir. For comparison, perf-6 measured 216 s for OAIZ's full pack on 0.5.10; that is a different pack.
