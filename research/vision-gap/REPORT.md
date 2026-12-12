# polint 0.6.0 against the full vision, and the milestones to get there

Date: 2026-12-12. Engine: polint 0.6.0 (`e04d0673`, `origin/main`).
Host: `hermes-ax102`, 32 CPUs, shared, load 8 to 46 during the runs. `perf` is blocked, so cost is CPU seconds and peak RSS from `/usr/bin/time`.

This is a research report. It changes no engine code. One throwaway engine build was made outside the repository to test one cause (section 2.3); it is not in this branch.

## TL;DR

1. **The deep engine does not reach the first real user.** OAIZ runs 35 rules. None asks for a semantic view. They read raw source: 49 `SourceFiles` parameters, 58 regexes, and a 1,745-line hand-written Go scanner that re-derives functions, structs, routes, calls and imports. The route rule says of itself "it is not a call graph and it does not follow indirection through interfaces".
2. **On OAIZ's own Go toolchain the deep Go views fail today.** With Go 1.27, polint 0.6.0 reports 5,265 `GoPackagesLoadFailed` diagnostics and blocks every rule that asks for `CallGraph`, `Routes` or Go `DataFlow`. Cause: the Go sidecar pins `golang.org/x/tools v0.49.0`, which cannot read Go 1.27 export data (version 5).
3. **With a newer `x/tools` the views work on OAIZ, but they are expensive.** A throwaway build with `x/tools v0.53.0` loads OAIZ's backend: 30,163 functions, 515 routes (gin 442, Watermill 51, net/http 22), 489 of 515 handlers resolved, 201,051 call edges. The cost is 48.8 s cold, 21 to 30 s warm, and 4.9 GB peak. OAIZ's syntax-only check takes about 5 s warm and 0.87 GB. The first run after the change timed out at the 120 s default.
4. **Go is near certified L4. TS/JS is not.** Go: summary-based taint with access paths and repository models; the taint corpus scores precision 94.6% and recall 100% (53 cases); L4 probes pass 10/10 and 20/20 twins. TS/JS: `DataFlow::flows` does not answer TS/JS. The L4 TS probes pass 5/10, and 4 of 20 must-not-report twins report.
5. **The JS/TS call graph improved a lot since 0.5.9, with 0 wrong exact targets.** Tune set, no types: exact recall 63.9% (+16.4), exact + conservative recall 92.1% (+17.2). Held-out: exact 42.3% (+10.0), exact + conservative 92.4% (+4.4). Conservative precision went down on the tune set (60.6%, −7.4), mostly on zod. 8 edges are lost on express.
6. **Three finished-looking layers are reachable only by tests:** the SQLite semantic store, package-graph export and stitch, and the correction layer. That breaks the owner's "No Side Engines" rule (an engine gain is done when a rule can use it). There is no `polint graph` command.
7. **Recommended first milestone: "Deep Go views on OAIZ".** One PR makes the Go semantic frontend load modules built by current Go, makes a deep Go check on a 9,000-file repository fit normal check time, and ships three generic route, client and layering policies on typed views. Measure: packages loaded, deep-check cost on OAIZ, and agreement of ported rules with OAIZ's regex rules.

## 1. Method and data

| What | How | Data file |
|---|---|---|
| JS/TS call graph | `bench.py compare --base v0.5.9 --runs 1` with `POLINT_TS_TYPESCRIPT` (TypeScript 5.9.3), 15 packages, no-types and typed plans | [`data/js-bench-vs-0.5.9/compare.md`](data/js-bench-vs-0.5.9/compare.md), `compare.json` |
| Capability probes, taint corpus | `cargo test -p polint --lib -- capability_probe_certification_rollup taint_corpus_meets_its_precision_and_recall_gate` with `GOTOOLCHAIN=go1.25.5` | [`data/probes-and-taint-corpus.log`](data/probes-and-taint-corpus.log) |
| What OAIZ's rules use | parse of `.polint/rules/src/*.rs` at OAIZ `f5a0fec5cd` | [`data/oaiz-rule-census.json`](data/oaiz-rule-census.json) |
| Deep Go views on OAIZ | a probe rule (`Functions` + `CallGraph` + `Routes`, one info diagnostic with counts) on an unmodified `git archive` of OAIZ, scope `core/**/*.go`, `POLINT_JOBS=4` | [`data/oaiz-deep-go-views.json`](data/oaiz-deep-go-views.json), [`data/probe-pack/`](data/probe-pack/) |
| Thin-SDK rule-host build | `cargo build --release -j 4` of the probe pack into an empty target dir | same JSON |
| Code state | reading the code at `e04d0673`; paths below | – |

Limits of the method:

- One run per measurement on a loaded, shared host. Wall time moves with load. Use CPU seconds and peak RSS to compare.
- The bench's ± column is against **v0.5.9**, not against the merge-base. This branch has no code change, so the merge-base is the same engine and every ± would be 0. v0.5.9 is the engine that the last package-graph research (`ITERATION-2-RESEARCH.md`) measured.
- The bench cost table covers only zod and async; that is what the default compare measures.
- OAIZ is a private repository. This report gives counts and rule file names, no OAIZ code.

## 2. Measured state of polint 0.6.0

### 2.1 JS/TS call graph (standard table, ± against v0.5.9)

Pooled rows. The per-package rows are in [`compare.md`](data/js-bench-vs-0.5.9/compare.md).

| Set | Plan | Tier | Recall | ± | Precision | ± | F1 | ± |
|---|---|---|---|---|---|---|---|---|
| tune | no types | exact | 63.9% | +16.4 | 100.0% | +0.0 | 78.0% | +13.6 |
| tune | no types | exact + conservative | 92.1% | +17.2 | 60.6% | **−7.4** | 73.1% | +1.8 |
| tune | no types | all | 93.6% | +0.3 | 43.0% | +27.6 | 58.9% | +32.4 |
| held-out | no types | exact | 42.3% | +10.0 | 100.0% | +0.0 | 59.4% | +10.7 |
| held-out | no types | exact + conservative | 92.4% | +4.4 | 92.0% | **−0.9** | 92.2% | +1.8 |
| held-out | no types | all | 92.4% | +1.1 | 92.0% | +0.1 | 92.2% | +0.6 |
| tune | with types | exact | 63.9% | +16.4 | 100.0% | +0.0 | 78.0% | +13.6 |
| tune | with types | exact + conservative | 92.4% | +15.7 | 60.6% | **−7.9** | 73.2% | +0.8 |
| held-out | with types | exact + conservative | 92.5% | +3.6 | 91.9% | **−0.9** | 92.2% | +1.4 |

Other results of the same run:

| Measure | v0.5.9 → 0.6.0 |
|---|---|
| Wrong exact targets | 0 → 0 |
| Edges lost | 8, all on express, no types and typed: `this.get('view')`, `'view engine'`, `'views'`, `'env'` → `lib/application.js:472`, "left all". Not explained by this report. |
| Heuristic edges, no types | tune 49,644 → 7,531; held-out 334 → 4 |
| zod CPU, no types / typed | 11.41 → 3.94 s / 30.74 → 11.14 s |
| async CPU, no types / typed | 6.36 → 0.84 s / 20.68 → 2.91 s |

Reading (interpretation):

- The tune-set loss in exact + conservative precision is mostly zod (43.0%, −42.4). `ITERATION-2-RESEARCH.md` explains it: the old walker was turned off, so 426 zod edges moved from the heuristic tier into the conservative tier, and three zod sites hold 127 of its 132 unobserved targets. The "all" tier on zod moved only −0.4.
- Types add little now: +0.3 points of exact + conservative recall on the tune set. The typed plan costs about 3 times the CPU of the untyped plan on zod.
- The held-out exact recall (42.3%) is still 21.6 points below tune (63.9%). Iteration 2 showed that this comes from the construct mix (`this`, parameters, other locals), not from overfitting.

### 2.2 Probes and taint corpus

| Suite | Go | TypeScript |
|---|---|---|
| L1 probes (positives, twins) | 4/4, 4/4 | 4/4, 4/4 |
| L2 probes | 5/5, 5/5 | 5/5, 5/5 |
| L3 probes | 6/6, 7/7 | 6/6, 7/7 |
| L4 probes (seed set) | 10/10, 20/20 | **5/10, 16/20** |
| Taint corpus | 53 cases: tp 53, fp 3, fn 0; precision 94.6%, recall 100% | no corpus |

The TS L4 failures: five positives not reported (helper taint `flow-01` to `flow-04`, refined-must `refined-10`), and four twins reported that must not be (unrealizable paths `flow-05` and `refined-09`, dynamically unreachable `reach-06` and `reach-08`).

Caveat: the taint corpus is small and was written beside the solver. It is a regression net, not an independent accuracy claim.

### 2.3 Deep Go views on OAIZ

| Run | Wall s | CPU s | Peak RSS | Result |
|---|---|---|---|---|
| 0.6.0 as released, host Go 1.27.4 | 19.7 | 35.2 | 3.3 GB | Go semantic failed: 5,265 `GoPackagesLoadFailed` ("export data version 5 is greater than maximum supported version 4"); rule `capability_blocked` |
| Throwaway build, `x/tools v0.53.0`, default 120 s timeout, first run | 145.5 | 660.2 | 3.7 GB | `GoSubprocessTimeout` at 120 s. Likely the first build of the sidecar and of Go's build cache for the new `x/tools` (not verified) |
| Same build, timeout 30 min, empty polint cache | 48.8 | 145.0 | 4.9 GB | Analysed |
| Same, warm (3 runs) | 20.6 / 21.6 / 29.7 | 27.7 / 28.6 / 36.3 | 4.87 GB | Analysed, same answer |
| Same, one Go file edited (2 runs) | 30.2 / 49.3 | 39.7 / 46.7 | 4.9 to 5.0 GB | Analysed, same answer |
| Reference: OAIZ's own 35 syntax rules, 0.6.0, whole repo, warm (from #171) | 4.80 | 12.41 | 0.87 GB | – |

What the views return on OAIZ's backend (scope `core/**/*.go`, 4,116 files):

| Fact | Count |
|---|---|
| Functions | 30,163 |
| Routes | 515: HTTP 464, messages 51; gin 442, Watermill 51, net/http 22 |
| Routes with complete path / complete middleware | 511 / 512 |
| Handlers resolved to a function | 489 of 515 |
| Routes with a middleware whose name contains `Auth` | 38 |
| `Routes::complete()` | true |
| Call edges | 201,051: `Exact/Static` 146,546; `SetupAware/VTA` 33,901; `Conservative/ClassHierarchy` 16,603; `Conservative/TypeHierarchy` 989; `Heuristic` 12 |
| Edges to a function in the scan / to an external symbol | 103,332 / 94,719 |
| `call_graph` completeness | `Degraded` (dynamic property, framework dispatch, missing semantic reference, unsupported syntax, defer, go, panic, recover, reflect, select) |

Nothing here measures whether those routes and edges are right. No Go real-repository oracle exists in the repository; the Go x/tools oracle is partial (strategy 01, §5.3). Mark accuracy on OAIZ as **unmeasured**.

### 2.4 Rule-host build

The thin SDK (#171) makes a rule pack build without the engine. The probe pack builds from an empty target dir in **10.2 s wall, 29.6 CPU-s, 0.59 GB peak**. For scale: perf-6 measured 216 s and 3.6 GB for OAIZ's full pack on 0.5.10. That is a different pack (OAIZ also builds `regex` and `oxc_*` directly), so the two numbers are not a like-for-like ratio.

### 2.5 What OAIZ's rules use

| Measure | Value |
|---|---|
| polint pin in OAIZ's rule pack | `0.5.0` (current release 0.6.0) |
| Rules / rule files / lines | 35 / 37 / 11,786 |
| Largest files | `go_source.rs` 1,745 (a hand-written Go scanner), `endpoint_authority.rs` 1,206, `integration_tenant_isolation_tests.rs` 1,194, `integration_module_layers.rs` 754, `clickhouse_query_ownership.rs` 735 |
| View parameters | `SourceFiles` 49, `Imports` 7, `ChangedFiles` 6, `ChangedFileRef` 5, `GoTests` 3, `StringLiterals`, `FileMetrics`, `FunctionMetrics`, `ComplexityMetrics` 1 each |
| Parameters of a semantic view (`Symbols`, `References`, `ResolvedImports`, `Calls`, `CallGraph`, `ControlFlow`, `DataFlow`, `Routes`, `GoTypes`, …) | **0** |
| `Regex::new` calls | 58 |

`go_source.rs` re-derives what polint already has as views: `parse_functions` (`Functions`), `discover_routes` (`Routes`), `call_expressions` (`Calls`, `CallGraph`), `go_import_paths` and `import_specs` (`Imports`, `ResolvedImports`), `domain_interface_implementers` (`GoTypes`). Sections 2.3 and 2.5 together give the likely reason: when the views would have helped, they did not load on OAIZ's toolchain, and they cost several times a syntax check.

## 3. Re-score: levels L2 to L6

"Measured" means a number from this report or a named committed report. "Unmeasured" means the code exists and nothing measures it.

| Level | Go | TS/JS | Status |
|---|---|---|---|
| L2 names and types | Symbols, references, resolved imports, module graph, `GoTypes`, `GoTypeDecls` from the `go/packages` sidecar (`crates/polint/src/sdk/go_types.rs`, `sdk/facts.rs`) | Oxc symbols and references, resolved imports, module graph; TypeScript checker sidecar for call types (`crates/polint/src/ts/types/`) | **Certified by probes** (5/5 each). Fails on Go 1.27 modules today (section 2.3). |
| L3 one function's flow | MIR with terminators, CFG, dominance, six local domains; branch predicates bound (`go/mir/lower.rs:465`, `ts/mir/lower.rs:533`) | same | **Certified by probes** (6/6, 7/7 each). |
| L4 across functions | Taint solver with summaries per (body, entry fact), reused across callers, k-limited access paths, models as data, step budgets and a deadline reported as unknowns (`analysis_neutral/taint/mod.rs`, `taint/solver.rs`); typed call graph with static, VTA, CHA and type-hierarchy edges; `Routes` for gin, chi, net/http, Watermill and repo models | Call graph with exact and conservative tiers from points-to (`ts/points_to.rs`), types as a filter; data flow only through `FlowQuery` / `forbidden`, a bounded value-flow search (default depth 8, `sdk/policy.rs:588`); `DataFlow::flows` answers Go only (`flow_queries.rs:24`) | **Go: near certified** (probes 10/10, 20/20; taint corpus P 94.6%, R 100%), real-repo accuracy unmeasured. **TS/JS: partial** (probes 5/10, 16/20; no taint corpus). Call graph measured (section 2.1). |
| L5 heap and selective sensitivity | VTA for function values and interfaces; field and access-path taint | Field-sensitive Andersen; closure-factory copies as selective context sensitivity (#171); per-package graphs with stitch (`ts/points_to/package_graph/stitch.rs:148`) | **Partial.** Closure copies measured inside #171 (async precision +6.6). Stitch measured only in iteration 1 (stitch cost 7 to 10% of whole analysis) and only reachable from tests. No L5 probes exist. |
| L6 feasibility | Predicates bound, nothing reads them for feasibility | same | **Absent.** |

## 4. Re-score: axes A to G

Grades use the 0 to 3 scale of `research/strategy/01-capability-ladder.md` §3.

| Axis | 2026-09 (v0.3.3) | 0.6.0 | Evidence |
|---|---|---|---|
| A. Honesty | 2 | **3** | `RuleCtx::completeness()` (`core/rule.rs:252`, #112) returns per-capability `Complete` / `Degraded` with reasons, seen on OAIZ (section 2.3); every call edge has precision and algorithm; `FlowAnswer::is_complete` and unknowns. Gap: a Go load failure becomes 5,265 diagnostics instead of one named cause. |
| B. Scale | 1 | **1 to 2** | excalidraw full pipeline 5.5 GB / 235 s (#110, not re-measured). OAIZ deep Go: 48.8 s cold, 4.9 GB (section 2.3). Budgets and deadlines are reported, not silent. Not measured: grafana; a runtime memory ceiling. |
| C. Latency | 1 | **1** | Whole-layer binary cache (#171). A deep warm run on OAIZ is 21 to 30 s, an edit 30 to 49 s: not proportional to the change. SQLite store is test-only (`analysis_kernel/store/mod.rs:7-10`). No summary frontier. |
| D. Framework models | 1 | **2 for Go, 1 for TS/JS** | Go: documented repo models `.polint/models/*.toml` with `[[go_route]]` and `[[go_flow_source|sink|sanitizer|opaque|propagator]]`, validated, in the digests (`go/route_models.rs`, `go/flow_models.rs`, `docs/facts/routes.md`, `docs/facts/data-flow.md`). TS/JS: the platform model is built in; repo adaptation models load from `.polint/models` (`analysis/semantic_graph/provider.rs:29`) but are not documented as a user surface. No measured default-versus-extended delta. |
| E. Evidence | 2 | **2** | `evidence_v1` on flows with located steps (`sdk/dataflow.rs:380`); edges carry tier and algorithm. No slices for agents (`analysis_neutral/slicing` has no SDK view). |
| F. Authoring | 3 | **3** | Typed rules, capabilities from parameters, `polint new-rule`, `test`, `facts`, `inspect`, `explain`, `unknowns`; thin SDK builds a pack in 10.2 s. But the first user writes regex rules (section 2.5), so the authoring path does not yet lead agents to the deep views. |
| G. Measurement | 1 | **2** | JS bench with tiers, held-out set and outside tools; capability probes L1 to L4; Go taint corpus; manual `eval-gate` and `bench-run` workflows; `make js-bench-compare` standard table. Missing: TS taint corpus, any real-repo Go accuracy, competitor runs on taint, mutation suite. |

One-line placement: **polint 0.6.0 is certified L3 for both languages, near-certified L4 for Go, partial L4 for TS/JS with a strong call graph, partial L5, no L6.** The axes are strong on honesty and authoring and weak on latency. The main defect is reach: the first user cannot load the deep Go views, and its rules do not use them.

## 5. Old plan items: status

Status words: **done** (in code and reachable by users), **partly**, **test-only** (in code, reachable only by tests or the bench), **open**, **obsolete** (replaced by a later decision; the replacement is named).

| Item | Source | Status | Evidence or replacement |
|---|---|---|---|
| PR 1–4, 6–11, 17: kernel, provenance, eval harness, snapshots and keys, manifests and `polint test`, semantic index, module topology, MIR, CFG, direct calls, type/value/alias substrate | `research/ROADMAP.md` 22-PR list | done | Phases 20 to 36; the unchecked boxes are stale |
| PR 5 SQLite store | 22-PR list | test-only | `analysis_kernel/store/mod.rs:7-10`: "Production never enables the store". Persistence ships as the binary layer cache (#171) |
| PR 12 abstract domains | 22-PR list | partly | Six local domains; no interprocedural lifting |
| PR 13 summaries | 22-PR list | partly | Go taint summaries with access paths; TS/JS summaries are whole-parameter |
| PR 14 demand queries, SCC cache | 22-PR list | partly | `analysis_neutral/demand` exists; no persisted summaries |
| PR 15 extension sink | 22-PR list | partly | Host side only; no author surface or CLI |
| PR 16 entrypoints | 22-PR list | done for Go, partly for TS/JS | `Routes` (Go) with repo models; TS recognizers hard-coded |
| PR 18 refined call providers | 22-PR list | obsolete | Replaced by one `CallGraph` view with tiers (#156, #167) |
| PR 19 data flow | 22-PR list | done for Go, partly for TS/JS | `DataFlow::flows` Go only |
| PR 20 slicing and evidence | 22-PR list | evidence done; slicing test-only | No slice view |
| PR 21 benchmark adapters, gates | 22-PR list | done, gates obsolete | Owner rule 2026-12-03: no gates, no fixed targets; `make js-bench-compare` reports |
| PR 22 public SDK views | 22-PR list | done, open for `Effects` | `CallGraph`, `Routes`, `DataFlow::flows`, `GoTypes`; no `Effects` |
| Stage 0: on-demand oracle gate | strategy 03 | done | #109 `eval-gate.yml` |
| Stage 0: probe suite v1 | strategy 03 | done | #111; section 2.2 |
| Stage 0: taint corpus v0 | strategy 03 | partly | 53 Go cases; no TS; SecBench.js not scored |
| Stage 0: scale root cause | strategy 03 | done for excalidraw; open for OAIZ deep | #110, #124; section 2.3 |
| Stage 0: completeness accessor; bind predicates | strategy 03 | done | #112 |
| Stage 0: Phase 65 close | strategy 03 | obsolete | Store disabled in production; see Phase 65 below |
| Stage 1: TS type sidecar | strategy 03 | done, small effect | #121; +0.3 points recall now (section 2.1) |
| Stage 1: IFDS tabulation | strategy 03 | done for Go, open for TS/JS | `taint/solver.rs` summaries per (body, entry fact) |
| Stage 1: access-path summaries | strategy 03 | done for Go, open for TS/JS | `taint/mod.rs` "k-limited access paths" |
| Stage 1: models as data v1 | strategy 03 | done for Go, open for TS/JS | section 4, axis D |
| Stage 1: Phase 66 ingest | strategy 03 | obsolete | See Phase 66 |
| Stage 1: taint corpus v1 (150–200 cases) | strategy 03 | partly | 53 cases, Go only |
| Stage 2: summary manifests, invalidation frontier, warm review | strategy 03 | open | Milestone M4 |
| Stage 2: dependency package summaries | strategy 03 | test-only | Package-graph export and stitch are not called outside tests; `node_modules` is excluded in the default config (`config/mod.rs:294`, `:333`) |
| Stage 2: internal query engine | strategy 03 | obsolete | "No Side Engines": queries are methods on SDK views (`CallGraph::callers`, `paths`, `reachable`) |
| Stage 2: runtime envelope | strategy 03 | partly | Go 120 s subprocess timeout, flow deadline 120 s, budgets reported; no memory ceiling |
| Stage 3: parallel SCC closure, solver | strategy 03 | partly | Dense Tarjan, rayon chunks (#171) |
| Stage 3: grafana inside an envelope | strategy 03 | open, unmeasured | – |
| Stage 3: `polint graph` CLI | strategy 03 | open | No `graph` command (`cli/mod.rs:176`) |
| Stage 3: thin-SDK rule host | strategy 03 | done | #171; 10.2 s pack build |
| Stage 3: lexical search | strategy 03 | obsolete | Designated cut; no user asked for it |
| Stage 4: selective object sensitivity | strategy 03 | partly | Closure-factory copies (#171) |
| Stage 4: VTA-grade Go narrowing | strategy 03 | done, unmeasured on real repos | 33,901 VTA edges on OAIZ |
| Stage 4: IDE lifting; typestate; `Effects` view; agent-authored models and extension CLI | strategy 03 | open | – |
| Stage 5: feasibility; under-approximate review; differential publication; mutation suite; cross-language boundary | strategy 03 | open | – |
| Phase 65 generation manifest | `.planning` v2.0 | obsolete | Landed (#94), then disabled in production; the stored unit is now the package graph and the layer cache |
| Phase 66 fact and graph ingest | `.planning` v2.0 | obsolete | Same reason |
| Phase 67 summary persistence, frontier, warm review | `.planning` v2.0 | open | Milestone M4 |
| Phase 68 internal query engine | `.planning` v2.0 | obsolete | "No Side Engines"; view methods |
| Phase 69 public `polint graph` CLI | `.planning` v2.0 | open | Milestone M5 |
| Phase 70 lexical search | `.planning` v2.0 | obsolete | Cut |
| Phase 71 recovery, pruning, scale gates | `.planning` v2.0 | partly | Layer-cache orphan GC (#171); the rest moves to M4 |
| Phases 72–77 measurement, read all code, call rule and budgets, lower value flow, scale and tiers, types in the solver | `.planning` v2.1 | done | #156, #160, #167; summaries record acceptance gaps; section 2.1 |
| Phase 78 package graph v0 and stitch | `.planning` v2.1 | test-only | `ts/points_to/package_graph/stitch.rs:148`; callers are tests |
| Phase 79 correction layer | `.planning` v2.1 | test-only | `analysis_neutral/package_graph/corrections.rs`; callers are tests |

## 6. The largest gaps, ranked by value to users

Users here are agents writing repo-local rules, and OAIZ as the first real user.

| Rank | Gap | Why it ranks here |
|---|---|---|
| 1 | **Deep Go views do not load on current Go** (`x/tools v0.49.0`, section 2.3) | Every OAIZ rule that would use `Routes`, `CallGraph` or Go `DataFlow` is blocked. The failure shows as 5,265 diagnostics, not one cause. Cheap to fix, and it unblocks everything else for Go users. |
| 2 | **Deep checks are slow and heavy on a real repo** (48.8 s cold, 21–30 s warm, 4.9 GB, against ~5 s and 0.87 GB for syntax rules) | An agent or CI pays this on every check once one rule asks for a deep view. A 120 s default timeout fails the first run. |
| 3 | **The authoring path does not lead to the views** (0 of 35 OAIZ rules; a 1,745-line Go scanner; OAIZ pins 0.5.0) | The product thesis is typed views instead of prompt rules and regex. Regex rules miss interfaces and indirection, which OAIZ's own route rule states. |
| 4 | **TS/JS data flow is not on the summary solver** (L4 TS probes 5/10, 4 false twins; no TS taint corpus) | OAIZ has 11,223 TS files (perf-6 A). TS security and data policies get a bounded search that misses helpers and reports unrealizable paths. |
| 5 | **Dependencies are not in user runs** (package graphs test-only; `node_modules` excluded) | Calls into libraries stay open or external; 94,719 of OAIZ's backend edges end at an external symbol. The package-graph work does not yet reach a rule. |
| 6 | **No warm reuse of deep work** (store test-only; edit run 30–49 s) | Needed before deep rules can run in an agent's edit loop. |
| 7 | **No graph queries for agents** (no `polint graph`) | Agents writing rules must guess what the facts contain; `polint facts sample` shows rows, not callers or paths. |
| 8 | **TS/JS framework models are not a user surface** | The extension thesis for the larger language at OAIZ. |
| 9 | **L5/L6 precision** (tune conservative precision 60.6%: zod 43%, async 80.6%, underscore 50.1%; no feasibility) | Matters for exact-tier rules and false positives, but after reach and data flow. |
| 10 | **No independent accuracy claim** (no real-repo Go oracle, no TS taint corpus, no competitor taint runs) | Needed to trust and publish; each milestone above must add its own measurement first. |

## 7. Milestones for the Linear project "polint: full vision"

In dependency order. No issues, no dates, no targets. The rule for every milestone: maximise the measurement, with no regression in precision, recall or speed on the existing suites (JS bench per package and tier, probes, taint corpus, OAIZ check cost), and 0 wrong exact targets.

| # | Name | Goal (what a user can do after it) | Measurement | Depends on | Main risk |
|---|---|---|---|---|---|
| M1 | **Deep Go views on OAIZ** | Write route, client, layering and data-flow rules for a 9,000-file Go repo on current Go with `Routes`, `CallGraph`, `GoTypes` and `DataFlow`, in normal check time. | Go packages loaded / failed on OAIZ; deep check cold, warm, edit wall, CPU, RSS on OAIZ `core`; ported-rule agreement with OAIZ's regex rules (same / new / lost, each new or lost case judged); rule lines and regex count after the port | none | Whole-program load of ~5,000 packages stays heavy; real-repo accuracy has no oracle |
| M2 | **TS/JS data flow on the summary solver** | Ask `DataFlow::flows` about TS/JS: a request value through helpers to a sink, with paths, unknowns and repo models. | L4 TS probes (5/10, 16/20 today); a new TS taint corpus with a held-out half, P and R; JS bench unchanged; CPU on bench packages | M1 (shared solver changes measured on Go first) | JS dynamic code makes summaries imprecise; unrealizable-path reports |
| M3 | **Dependencies analysed once, stitched in every run** | Rules see edges and flows through `node_modules` and Go module dependencies, and each dependency version is analysed once per machine. | Edges ending at an external symbol on OAIZ and the bench trees; bench recall on whole trees; composition test (stitched = whole); cold and warm cost; stored size per MB of source (3.4 MB/MB in iteration 1) | M2 (package graphs must carry flow summaries) | Stored size; identity stability across versions |
| M4 | **Warm deep runs proportional to the change** | Keep deep rules on in the edit loop and CI: an edit recomputes the changed packages and the summaries that depend on them. | OAIZ deep warm and one-file-edit wall, CPU, RSS (21–30 s and 30–49 s today); recompute-set size; cold and warm output byte-identical | M1, M3 | Stale reuse gives wrong results; invalidation inputs missed |
| M5 | **Agents query the graph** | Ask `polint graph callers/callees/paths/routes/flows` from the shell, with the same answers the SDK views give, before writing a rule; generated skill text steers to typed views. | Answer parity with the views (tests); warm latency on OAIZ; agent trials: port a regex rule to views, count passes and iterations | M4 (latency) | A public CLI contract that must stay supportable |
| M6 | **Selective precision (L5, L6)** | Write exact-tier rules on callback-heavy JS and guard rules proven on every path, with fewer false positives. | Conservative precision per bench package (zod 43%, async 80.6%, underscore 50.1% today); L5 and L6 probes (new); taint-corpus twins; cost | M2, M4 | Cost growth; lost recall |
| M7 | **Published accuracy** | Hand a skeptic reproducible numbers against Jelly, CodeQL and Semgrep on public corpora, and a mutation suite. | Differential tables with adjudicated disagreements; mutation catch rate; all lanes reproducible from a clone | M2, M6 | Licences of competitor tools; adjudication effort |

## 8. Recommended first milestone: M1 as one PR

Why M1 first: it is the only gap that blocks the first user completely, its first cause is small and known, and every later milestone needs a real repository where deep rules run.

**Scope of the PR** (one PR, not stacked):

1. **Load current Go.** Move both Go sidecars (`crates/polint/src/go-sidecar/polint-go-frontend`, `polint-go-symbols`) to an `x/tools` that reads the host toolchain's export data. The throwaway test used `v0.53.0`; that version raises the sidecar `go` line to 1.26, so the supported-Go statement and CI's Go version must move with it. When the toolchain is newer than the sidecar can read, emit one `polint/capability` diagnostic that names the cause, not one per package.
2. **Fit the first run and the warm run.** The first run after the change hit the 120 s default (`go/process_runner.rs:11`). Measure where the 48.8 s cold and 21 to 30 s warm go on OAIZ (sidecar load, MIR, call graph, routes, rule host), and cut the largest stages. Candidates from the code: reuse the cached sidecar output on warm runs that change no Go file; load only the packages under the rules' file scope plus their dependencies; avoid building MIR and CFG for Go when only `Routes` and `CallGraph` are requested. Each cut is kept only if byte-identical output holds.
3. **Ship the views agents need, shown by examples.** Three generic example packs with temp-repo tests (public SDK only, `polint check --format json` assertions): every HTTP route has an auth middleware (`Routes`); no outbound HTTP client except through a named constructor (`CallGraph` externals); no import across declared layers (`ResolvedImports`). Add any view method the ports find missing, as additions only. Update the generated skill text so an agent reaches for these views before `SourceFiles` and regex.
4. **Measure on OAIZ outside the repository.** Port OAIZ's route-authority, outbound-client and layering rules to the views in a scratch copy, and report agreement with the regex rules in the PR description. No OAIZ code enters polint.

**The measurement it moves:** Go packages loaded on OAIZ (0 of ~5,265 today); deep-check cold, warm and edit cost on OAIZ `core`; ported-rule agreement and rule size.

**What it must not regress:** capability probes (all pass today, TS L4 seed as is); taint corpus (P 94.6%, R 100%); the JS bench per package and tier (not touched by Go changes, but run it); OAIZ's syntax-only check cost (about 4.8 s warm, 0.87 GB); thin-SDK pack build time (10.2 s); 0 wrong exact targets.

## 9. Decisions made in this report

The task said not to ask questions. These are the choices made, and why.

1. **± against v0.5.9, not the merge-base.** The merge-base equals this branch's engine, so every ± would be 0.
2. **One run per bench and OAIZ measurement.** Enough to rank gaps; the milestone PRs will use interleaved repeats.
3. **A throwaway engine build to test the `x/tools` cause.** Built from `git archive` in `/tmp`, not committed. Without it, the report could only say "fails", not "fails because, and then costs this".
4. **OAIZ copy from `git archive`, deep scope `core/**/*.go`.** OAIZ's own `.polint.toml` was replaced in the copy by a one-rule probe; OAIZ itself was not touched.
5. **Grades on the 0–3 axis scale of strategy 01**, so they compare with the 2026-09 scores.
6. **"Done" means reachable by a rule or the CLI.** Code reachable only from tests is "test-only", following "No Side Engines".
7. **Gap ranking by user reach first, then depth.** A blocked view ranks above a less precise one.
8. **M1 is Go first, although OAIZ has more TS files.** The Go deep stack is the more complete one and fails for a small reason; TS needs the solver work of M2.
9. **Typed plan numbers are given but not used to rank.** Types add +0.3 points now; their value returns in M2 and M6.

## 10. What was not checked

- Whether the 515 routes and 201,051 edges on OAIZ are correct. No oracle.
- Why the 8 express edges were lost between v0.5.9 and 0.6.0.
- The cause of the 120 s timeout on the first run with the new `x/tools` (probably Go build-cache warm-up).
- Whether `x/tools v0.53.0` is the right pin, and its effect on Go 1.25 hosts and on CI.
- grafana, hugo and excalidraw at 0.6.0 (not re-run).
- OAIZ's TS side with deep views.
- `make bench-run`, `make eval-gate` (Jelly, x/tools oracles): not run.
- The full test suite.
