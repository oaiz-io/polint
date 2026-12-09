# JS/TS engine CPU cost (after polint 0.5.10)

## TL;DR

- Across all 15 JS bench packages (0.5.10, 3× interleaved, 32 threads), pooled CPU is **28.79 s** (`base`), **63.04 s** (`refined`, **2.19×**), and **92.67 s** (`typed`, **3.22×**) **(measured)**.
- Analysis logic is not the main cost: **48%** of `refined` provider time (`18.1 s` of `37.7 s`, 1T) and **25%** of `base` (`4.0 s` of `16.1 s`, 1T) go to per-fact `FactMeta` hashing (`store_metadata`) and full-graph `output_digest` hashing on `InMemoryDerived` providers that no cache reads **(measured)**.
- Three redundant providers inflate cost: `polint.evidence` adds **30.1%** of `refined` overhead (`+6.54 s`, 1T) with zero SDK readers; `polint.cfg` runs TS lowering on `base` (`1.70 s`, 10.6% of `base`) with zero `base` readers; `polint.type_value_alias` adds **24.7%** of `refined` overhead (`+5.35 s`, 72% digest + metadata) **(measured)**.
- `feat/js-closure-copies` (`4aa6dff8`) adds **+9.7% to +11.5%** CPU on `zod`, `async`, and `underscore`, and **0%** on 11 other packages; dense-ranking `Solver::reached_bindings` cuts `zod` `into_result` **3.0×** (`578 → 191 ms`), and filtering factories to distinct callable arguments keeps **100%** of `async`'s **+6.6 pt** conservative precision **(measured)**.
- Top 3 single-PR tasks: (1) skip TS CFG lowering on `base` and make `polint.evidence` demand-only; (2) defer deep `FactMeta` and remove `InMemoryDerived` full-fact digests (fixing `DigestKeys`'s linear fallback); (3) dense-rank `reached_bindings`, switch `Solver` maps to `foldhash`, and use dense arrays in `detect_solver_summary_cycle`.

---

## Context and prior work

Read before profiling:

- **PR #130 (`origin/research/perf-levers`, `thoughts/perf-5.0-levers/` L1–L7)**: focused on rule-host compile (L1, L6, L7), rule memoization (L2, L3), consumer span helpers (L4), and syntax layer-cache binary encoding (L5). None of L1–L7 targeted the in-memory JS/TS deep provider stack.
- **Shipped speed PRs since #130**:
  - **#131**: deferred `syntax` metadata for metrics-only checks (deep providers still build `FactMeta` eagerly).
  - **#132**: cost-ordered rule dispatch.
  - **#133**: Go deep analysis and 256 MiB layer cache limit.
  - **#136**: memoized callable-flow walks on `zod`; added JS analysis bench.
  - **#138**: indexed call sites/places, packed provider digest buffers in parallel.
  - **#140**: bounded rule-host disk usage.
  - **#158**: O(1) UTF-8 columns, shared MIR closure tables, indexed MIR places, CoW callable-flow maps.
  - **#159**: numbered `Token` ranks (`TokenSet` in `described.rs`), cached prototype walks, reused evidence digest buffers, `StableKeyInterner::read_view` in symbol-graph sorts, streamed bench dumps.
  - **#167** (`946c1dbf`, released as `0.5.10` at `df3d33b7`): removed `ts/callable_flow` walker; added `make js-bench-compare`.

---

## Method

- **Baseline**: `origin/main` at `0.5.10` (`df3d33b7`, tree identical to `946c1dbf` plus version bump). Closure-copies branch: `feat/js-closure-copies` (`4aa6dff8`, directly on `5a844b1d` = `946c1dbf`).
- **Workload**: all 15 pinned packages in `tests/js-analysis-bench/inputs.toml` (7 tune, 8 held-out; 484 files, 3,637.9 KB shipped source), staged via `report.stage()` and `report.stage_typed()` with `eval::js_bench::tests::dump_js_bench_facts`.
  - `base`: `syntax,call_graph,symbols,references`
  - `refined`: `syntax,calls,control_flow,dataflow,call_graph,symbols,references`
  - `typed`: `refined` + `[languages.ts] type_sidecar = true` with `typescript@5.9.3` (`/srv/workspace/malmostad/node_modules/typescript`).
- **Host constraints**: `ax102` (AMD Ryzen 9 7950X3D, 32 logical CPUs), load average **23–173** during runs. `kernel.perf_event_paranoid = 4` blocks `perf stat`/`perf record`; `valgrind` is not installed.
- **Timing metric**: process CPU seconds (`ru_utime + ru_stime` from `wait4`, matching `scripts/bench-runner/bench_matrix.py`). Every comparative run interleaves variants across repeated rounds (`n = 3` for the 15-package matrix, `n = 5` for A/B branch comparisons). Noise bands report `(max - min) / (2 * median)` as `±%`.
- **Function & phase profiling**: a custom `LD_PRELOAD` `SIGPROF` (`ITIMER_PROF`, 997 µs CPU interval, 64-frame FP stack walk, unsetting `LD_PRELOAD` before child `node` spawns) ran on a `debuginfo=1 -C force-frame-pointers=yes` release build at `RAYON_NUM_THREADS=1`. At 1 thread, `ITIMER_PROF` samples every CPU millisecond uniformly (~980 samples/CPU-s, zero dropped samples), avoiding Linux's multi-thread `ITIMER_PROF` under-sampling bias on parallel stages. Provider sub-steps come from `RUST_LOG=polint::kernel::stage=debug,polint::points_to=info`.
- **Verification**: throwaway prototypes ran outside the worktree (`/tmp/polint-closure-src`), checked against untouched `0.5.10` fact dumps with `cmp` (byte-identical) and scored with `tests/js-analysis-bench/compare.py`.
- **Labels**: every number below is marked **(measured)** or **(estimated)**.

---

## Measured profile

### 1. Per-package CPU, RSS, and scaling (0.5.10, 32 threads, 3× interleaved, measured)

Pooled across all 15 packages (`3,637.9 KB`): **`base` = 28.79 s**, **`refined` = 63.04 s (2.19×)**, **`typed` = 92.67 s (3.22×)** (load 32.3 → 75.2).

| Package | Set | Files | KB | Base CPU s (±%) | Base ms/KB | Refined CPU s (±%) | Ref/Base | Ref ms/KB | Typed CPU s (±%) | Typ/Base | Peak RSS B/R/T MB |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `zod` | tune | 125 | 1322.5 | 10.78 (±5.6%) | 8.2 | 20.78 (±3.1%) | 1.93× | 15.7 | 26.92 (±5.9%) | 2.50× | 733 / 1148 / 1192 |
| `node-forge` | held | 49 | 948.9 | 6.54 (±6.4%) | 6.9 | 13.68 (±2.2%) | 2.09× | 14.4 | 17.64 (±5.8%) | 2.70× | 495 / 859 / 851 |
| `async` | tune | 129 | 313.0 | 2.55 (±4.1%) | 8.1 | 7.02 (±3.5%) | 2.75× | 22.4 | 8.45 (±6.6%) | 3.31× | 211 / 491 / 504 |
| `axios` | tune | 72 | 275.4 | 2.24 (±1.9%) | 8.1 | 4.62 (±7.8%) | 2.06× | 16.8 | 7.54 (±5.3%) | 3.37× | 205 / 335 / 348 |
| `acorn` | held | 1 | 229.2 | 1.72 (±2.1%) | 7.5 | 4.49 (±1.5%) | 2.62× | 19.6 | 6.27 (±4.1%) | 3.66× | 182 / 339 / 332 |
| `pako` | held | 1 | 45.8 | 0.86 (±2.8%) | 18.9 | 2.71 (±5.2%) | 3.14× | 59.2 | 4.27 (±6.1%) | 4.95× | 105 / 244 / 250 |
| `js-yaml` | held | 25 | 107.5 | 0.84 (±2.6%) | 7.8 | 2.10 (±3.1%) | 2.51× | 19.5 | 3.58 (±1.3%) | 4.27× | 115 / 180 / 236 |
| `commander` | tune | 7 | 123.6 | 0.75 (±2.4%) | 6.1 | 2.00 (±7.7%) | 2.66× | 16.2 | 3.40 (±11.2%) | 4.53× | 109 / 188 / 241 |
| `immer` | held | 17 | 93.3 | 0.68 (±5.8%) | 7.2 | 1.48 (±2.0%) | 2.19× | 15.8 | 3.16 (±4.7%) | 4.68× | 95 / 154 / 239 |
| `underscore` | tune | 1 | 67.3 | 0.57 (±0.9%) | 8.5 | 1.52 (±5.2%) | 2.65× | 22.6 | 2.75 (±11.3%) | 4.79× | 78 / 148 / 228 |
| `express` | held | 7 | 60.8 | 0.41 (±8.8%) | 6.7 | 0.93 (±12.1%) | 2.28× | 15.3 | 2.45 (±1.9%) | 5.99× | 74 / 112 / 228 |
| `nanostores` | held | 14 | 17.6 | 0.27 (±5.5%) | 15.5 | 0.53 (±12.7%) | 1.94× | 30.0 | 1.78 (±4.6%) | 6.50× | 56 / 74 / 230 |
| `chalk` | tune | 5 | 21.1 | 0.24 (±7.3%) | 11.4 | 0.50 (±10.5%) | 2.07× | 23.5 | 1.58 (±13.8%) | 6.61× | 53 / 68 / 224 |
| `dayjs` | tune | 1 | 7.0 | 0.23 (±7.9%) | 32.7 | 0.49 (±5.9%) | 2.15× | 70.1 | 1.71 (±12.1%) | 7.48× | 48 / 66 / 229 |
| `co` | held | 1 | 4.9 | 0.11 (±19.7%) | 23.0 | 0.20 (±13.5%) | 1.73× | 39.8 | 1.16 (±27.4%) | 10.27× | 38 / 44 / 203 |
| **Total (15)** | **all** | **484** | **3637.9** | **28.79** | **7.9** | **63.04** | **2.19×** | **17.3** | **92.67** | **3.22×** | — |

**Which package scales worst, and why?**

- **Worst per-KB scaling (non-trivial)**: **`pako`** (**18.9 ms/KB** `base`, **59.2 ms/KB** `refined`, **3.14×** `refined/base`, **measured**). `dist/pako.min.js` is a minified Terser bundle: it packs ~3× as many AST nodes, MIR ops, CFG blocks, and data-flow edges per KB as formatted source, amplifying `cfg` + `abstract_domains` + `data_flow` + `evidence`. (`dayjs` shows `32.7 / 70.1 ms/KB` for the same reason plus fixed startup cost on 7 KB.)
- **Worst multi-file per-KB scaling**: **`async`** (**8.1 ms/KB** `base`, **22.4 ms/KB** `refined`, **2.75×** `refined/base`, **measured**). Its 129 files have dense higher-order callback flow (`1,890` points-to sets > 64 objects, `75,411` copy edges on only `313 KB`), inflating `abstract_domains`, `data_flow`, and `evidence`.
- **Worst absolute and solver scaling**: **`zod`** (**10.78 s** `base`, **20.78 s** `refined`, **26.92 s** `typed`, **1.19 GB** peak RSS, **measured**). It produces **352,572 facts / 957k interned keys** on `base` and **1,089,885 facts / 1.68M keys** on `refined`. Its polymorphic schema helpers connect almost every file, creating **8,391 points-to sets > 64 objects** (max **1,409**), **142,211 solver vars**, and **508,718 copy edges** — making `points_to` (`run = 296 ms`, `result = 185 ms`) and `describe` (`541 ms`, 7.8% of `base`) grow super-linearly.

**Parallel CPU inflation (0.5.10 clean release, 2× median, measured):**

Running Rayon at default 32 threads burns **+58% to +84% more total CPU seconds** than 1 thread, with no wall-time gain past 4–8 threads, because parallel workers contend on `StableKeyInterner`'s `RwLock` + `Arc<str>` refcounts and glibc malloc arenas:

| Package & plan | 1T CPU (wall) | 4T CPU (wall) | 8T CPU (wall) | 32T CPU (wall) | 32T vs 1T CPU |
|---|---:|---:|---:|---:|---:|
| `zod` base | 6.39 s (6.41 s) | 7.11 s (5.47 s) | 8.70 s (6.31 s) | 10.93 s (6.16 s) | +71% |
| `zod` refined | 17.03 s (18.54 s) | 16.27 s (12.44 s) | 17.68 s (12.73 s) | 20.06 s (10.64 s) | +18% |
| `node-forge` base | 4.09 s (4.11 s) | 4.27 s (3.17 s) | 4.59 s (2.90 s) | 6.66 s (3.03 s) | +63% |
| `node-forge` refined | 8.10 s (8.12 s) | 9.41 s (6.63 s) | 10.61 s (6.18 s) | 13.73 s (6.35 s) | +70% |
| `async` base | 1.31 s (1.33 s) | 1.67 s (1.26 s) | 1.71 s (1.10 s) | 2.41 s (1.11 s) | +84% |
| `async` refined | 4.14 s (4.16 s) | 4.62 s (3.37 s) | 4.95 s (3.14 s) | 6.43 s (3.02 s) | +55% |

---

### 2. Phase split per package and plan (1T stage logs + SIGPROF `describe` split, measured)

Columns map directly to the 8 phases requested (`Parse` = `ts.syntax` + `module_graph` + `module_topology`; `Symb` = `symbol_graph`; `C+PT` = `semantic_mir` + `calls` + `identity` + `semantic_graph` excl. `describe` + `solver` + `refined_calls`; `Desc` = `describe_program` via SIGPROF; `Summ` = `direct_summaries` + SCC closure; `CtrlF` = `cfg` + `abstract_domains`; `DataF` = `type_value_alias` + `data_flow` + `evidence`; `Types` = `polint.ts.types` sidecar wall; `Emit` = `js_bench::Dump` + startup).

**Pooled 15-package phase share (1T, measured):**

| Plan | Total (ms) | Parse | Symbols | Constraints + PT | Describe | Summaries | Control flow | Data flow (+TVA/Ev) | TS Types | Emit |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `base` | 17,595 | 1.7% (291) | **23.1%** (4,063) | **50.6%** (8,907) | 4.5% (793) | 0.0% (0) | **10.1%** (1,780) | 1.3% (228) | 0.0% (1) | 8.7% (1,532) |
| `refined` | 40,703 | 0.7% (299) | 9.5% (3,859) | 22.6% (9,203) | 1.9% (770) | 0.7% (285) | **15.1%** (6,133) | **42.2%** (17,194) | 0.0% (0) | 7.3% (2,960) |
| `typed` | 60,969 | 0.5% (326) | 7.4% (4,487) | 18.4% (11,245) | 1.9% (1,175) | 0.5% (324) | 10.9% (6,626) | **27.3%** (16,664) | **28.3%** (17,241) | 4.7% (2,881) |

*(Note: in `typed`, `polint.ts.types` spawns a multi-threaded `node` TypeScript compiler process: 17.2 s wall, ~30.0 s child+parent CPU across all 15 packages, adding ~450–800 ms fixed `node` startup per small package and 5.1 s on `zod`.)*

**Per-package phase split, `base` plan (1T ms, measured):**

| Package | Total | Parse | Symb | C+PT | Desc | Summ | CtrlF | DataF | Emit |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `zod` | 6,939 | 75 | 1,862 | 3,473 | 541 | 0 | 528 | 69 | 391 |
| `node-forge` | 3,870 | 34 | 783 | 2,106 | 148 | 0 | 455 | 63 | 280 |
| `axios` | 1,389 | 39 | 308 | 682 | 24 | 0 | 178 | 26 | 132 |
| `async` | 1,298 | 27 | 176 | 735 | 30 | 0 | 101 | 16 | 213 |
| `acorn` | 1,126 | 6 | 167 | 644 | 21 | 0 | 145 | 17 | 126 |
| `pako` | 527 | 2 | 162 | 223 | 4 | 0 | 85 | 8 | 43 |
| `js-yaml` | 487 | 23 | 114 | 215 | 4 | 0 | 77 | 6 | 48 |
| `commander` | 447 | 14 | 78 | 223 | 8 | 0 | 60 | 6 | 58 |
| `underscore` | 410 | 3 | 142 | 176 | 4 | 0 | 41 | 4 | 40 |
| `immer` | 384 | 15 | 125 | 154 | 3 | 0 | 40 | 4 | 43 |
| `express` | 239 | 16 | 46 | 107 | 2 | 0 | 28 | 5 | 35 |
| `chalk` | 163 | 22 | 39 | 56 | 1 | 0 | 12 | 1 | 32 |
| `dayjs` | 156 | 2 | 30 | 59 | 1 | 0 | 14 | 2 | 48 |
| `nanostores` | 123 | 13 | 26 | 44 | 1 | 0 | 13 | 1 | 25 |
| `co` | 37 | 0 | 5 | 10 | 1 | 0 | 3 | 0 | 18 |

**Per-package phase split, `refined` plan (1T ms, measured):**

| Package | Total | Parse | Symb | C+PT | Desc | Summ | CtrlF | DataF | Emit |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `zod` | 12,700 | 78 | 1,765 | 3,290 | 558 | 108 | 1,233 | 4,951 | 717 |
| `node-forge` | 8,883 | 32 | 752 | 2,138 | 124 | 40 | 893 | 4,007 | 897 |
| `async` | 5,981 | 33 | 173 | 1,226 | 32 | 49 | 1,046 | 3,014 | 408 |
| `axios` | 3,108 | 30 | 333 | 651 | 15 | 25 | 539 | 1,336 | 179 |
| `acorn` | 2,939 | 5 | 157 | 685 | 16 | 17 | 422 | 1,436 | 201 |
| `pako` | 1,619 | 4 | 167 | 238 | 2 | 4 | 429 | 694 | 81 |
| `commander` | 1,193 | 17 | 75 | 250 | 8 | 11 | 373 | 369 | 90 |
| `js-yaml` | 1,163 | 22 | 120 | 185 | 3 | 7 | 357 | 404 | 65 |
| `underscore` | 846 | 2 | 84 | 136 | 2 | 7 | 254 | 297 | 64 |
| `immer` | 837 | 24 | 118 | 157 | 2 | 6 | 200 | 266 | 64 |
| `express` | 519 | 16 | 40 | 93 | 2 | 4 | 152 | 162 | 50 |
| `dayjs` | 295 | 0 | 23 | 49 | 2 | 2 | 80 | 96 | 43 |
| `chalk` | 291 | 18 | 25 | 50 | 2 | 2 | 78 | 70 | 46 |
| `nanostores` | 264 | 18 | 23 | 45 | 1 | 3 | 65 | 77 | 32 |
| `co` | 65 | 0 | 4 | 10 | 1 | 0 | 12 | 15 | 23 |

**Per-package `polint.ts.types` sidecar wall time in `typed` plan (1T ms, measured):**
`zod`: 5,125 | `axios`: 2,816 | `node-forge`: 1,377 | `async`: 835 | `acorn`: 810 | `immer`: 772 | `commander`: 754 | `js-yaml`: 694 | `pako`: 669 | `express`: 610 | `chalk`: 596 | `nanostores`: 596 | `underscore`: 578 | `dayjs`: 555 | `co`: 454.

---

### 3. Top 15 functions by CPU (1T SIGPROF, pooled 15 packages, measured)

In raw self-IP samples, glibc `memcpy`/`memmove`/`_int_malloc`/`_int_free` accounts for **34–38%** of CPU, driven by `String`/`Vec` allocations during key formatting, sorting, and digesting. The tables below charge `libc`/allocator/memcpy frames to the innermost `polint`/`oxc`/`serde_json`/`sha2` function on the stack (`base`: `n = 17,103`; `refined`: `n = 39,274`; `typed` Rust process: `n = 42,700`).

*(Rayon worker closures inside `DigestParts` and `record_family_metadata` whose inner frame is `FnMut::call_mut` account for an additional 7.5% (`base`), 10.1% (`refined`), and 9.6% (`typed`) of total samples and are shown as `#1` below.)*

| Rank | `base` function | % | `refined` function | % | `typed` (Rust) function | % |
|---:|---|---:|---|---:|---|---:|
| 1 | `rayon` worker closure (`DigestParts` / `record_family_metadata`) | 7.5% | `rayon` worker closure (`DigestParts` / `record_family_metadata`) | 10.1% | `rayon` worker closure (`DigestParts` / `record_family_metadata`) | 9.6% |
| 2 | `core::metadata::metadata_payload_digest` | 4.5% | `core::metadata::metadata_payload_digest` | 6.4% | `core::metadata::metadata_payload_digest` | 6.1% |
| 3 | `analysis_api::metadata::write_stable_key_text` | 4.5% | `stable_key::StableKeyInterner::resolve` | 5.3% | `stable_key::StableKeyInterner::resolve` | 5.4% |
| 4 | `stable_key::StableKeyInterner::resolve` | 4.4% | `evidence::provider::derive_evidence_with_cache_stats` | 5.0% | `evidence::provider::derive_evidence_with_cache_stats` | 4.5% |
| 5 | `symbol_graph::stable_id::StableSymbolKey::stable_key` | 3.4% | `eval::js_bench::dump_tree` | 3.3% | `stable_key::StableKeyInterner::sort_by_key_text` | 3.0% |
| 6 | `eval::js_bench::dump_tree` | 2.3% | `analysis_api::metadata::write_stable_key_text` | 2.9% | `analysis_api::metadata::write_stable_key_text` | 2.9% |
| 7 | `serde_json::ser::format_escaped_str` | 2.2% | `stable_key::StableKeyInterner::sort_by_key_text` | 2.8% | `eval::js_bench::dump_tree` | 2.8% |
| 8 | `stable_key::StableKeyInterner::intern` | 2.1% | `serde_json::ser::format_escaped_str` | 2.2% | `serde_json::ser::format_escaped_str` | 2.0% |
| 9 | `analysis_api::digest::Digest::from_parts` | 2.0% | `evidence::store::EvidenceStore::from_output` | 1.9% | `analysis_api::metadata::FactMetaStore::insert` | 1.8% |
| 10 | `symbol_graph::stable_id::StableReferenceKey::stable_key` | 1.8% | `analysis_api::metadata::FactMetaStore::insert` | 1.9% | `stable_key::StableKeyInterner::intern` | 1.7% |
| 11 | `sha2::sha256::x86::digest_blocks` | 1.7% | `sha2::sha256::x86::digest_blocks` | 1.6% | `symbol_graph::stable_id::StableSymbolKey::stable_key` | 1.6% |
| 12 | `analysis_api::metadata::FactMetaStore::insert` | 1.4% | `stable_key::StableKeyInterner::intern` | 1.6% | `sha2::sha256::x86::digest_blocks` | 1.5% |
| 13 | `stable_key::StableKeyInterner::sort_by_key_text` | 1.3% | `symbol_graph::stable_id::StableSymbolKey::stable_key` | 1.5% | `evidence::store::EvidenceStore::from_output` | 1.5% |
| 14 | `places::PlaceTableBuilder::insert_typed_with_context` | 1.3% | `domains::solver::IdeDomainSolver::solve_with_output_mode` | 1.3% | `domains::solver::IdeDomainSolver::solve_with_output_mode` | 1.4% |
| 15 | `ts::constraints::described::TokenSet::insert` | 1.2% | `domains::state::ProductState::join_into` | 1.3% | `stable_key::StableKeyInternerState::find` | 1.2% |

**Key takeaway**: 11 of the top 15 functions on `base` and 10 of the top 15 on `refined` are **stable-key formatting/interning/resolving, `FactMeta` payload hashing, or `output_digest` JSON/Debug serialization + SHA-256** — not parsing, points-to solving, or domain analysis.

---

### 4. Question 2: Refined vs base provider breakdown and redundancy (1T, measured)

Provider sum across all 15 packages rises from **16,065 ms** (`base`) to **37,743 ms** (`refined`), an addition of **+21,678 ms (+135%, 2.35× provider time; 2.19× total 32T CPU)**.

| Provider | Base (ms) | Refined (ms) | Delta (ms) | Share of delta | Main sub-steps in `refined` (ms) | Redundant with `base` or unused? |
|---|---:|---:|---:|---:|---|---|
| `polint.evidence` | 0 | 6,536 | **+6,536** | **30.1%** | `store_metadata` 3,212; `digest` 1,961; `data_flow` 732; `normalize` 390; `control_dep` 241 | **Unused by all SDK views and rules.** `sdk/dataflow.rs` builds `flow_evidence` from `Flow`; `slicing::*` is test-only. |
| `polint.type_value_alias` | 228 | 5,577 | **+5,349** | **24.7%** | `digest` 2,945; `store_metadata` 1,039; `ts_js_facts` 904; `alias_answers` 238; `points_to` 259 | **72% digest + metadata**; runs a **second** MIR points-to solver (`output_with_solved_sets`) beside `polint.solver`. |
| `polint.data_flow` | 0 | 5,081 | **+5,081** | **23.4%** | `digest` 2,119; `store_metadata` 1,681; `direct_calls` 505; `normalize` 353; `local_flow` 238 | **75% digest + metadata** on an `InMemoryDerived` provider. |
| `polint.abstract_domains` | 81 | 2,360 | **+2,279** | **10.5%** | `solve` 1,744 (`ProductState::join_into` 22%); `materialize` 159; `digest` 153; `store_metadata` 146 | Only feeds `direct_summaries` reachability; `refined` adds 1.74 s solve for 285 ms of summaries. |
| `polint.cfg` | 1,699 | 3,773 | **+2,074** | **9.6%** | `derived_normalize` 1,103 (dom 357, postdom 285, cd 178, reach 131); `digest` +503; `store_metadata` +471 | **1,699 ms on `base` is 100% redundant**: `base` skips Go CFG lowering (`lower_go=false`) but still lowers all TS CFG bodies with zero `base` readers. |
| `polint.direct_summaries` | 0 | 285 | +285 | 1.3% | `build` 84; `scc_closure` 73; `store_metadata` 39; `digest` 28 | Needed for `dataflow` summaries; small. |
| `polint.solver` + `refined_calls` | 2,774 | 3,101 | +327 | 1.5% | `solver::engine` +183; `refined_calls` +123 | Same call graph as `base` (JS/TS refined adds no call rows of its own). |
| Other base providers (`symbol_graph`, `semantic_graph`, `semantic_mir`, `calls`, etc.) | 11,283 | 11,030 | -253 | -1.2% | Same work as `base` | `symbol_graph` + `semantic_graph` + `semantic_mir` parse every file 5× total with Oxc. |

**The single largest cross-cutting redundancy (measured):**

- All 13 deep providers (`semantic_mir` through `evidence`) declare `CachePolicy::InMemoryDerived` (`crates/polint/src/analysis_kernel/provider.rs:1660–2264`). `call_cache` skips JS/TS scans (`call_cache.rs:20–23`) and keys only on `go.syntax` when eligible.
- Yet across the 15 packages (1T), `digest` + `store_metadata` consume:
  - **`base`**: `2,071 ms` (`digest`) + `1,913 ms` (`store_metadata`) = **3,984 ms** (**24.8%** of provider time, excluding `symbol_graph`'s internal key/digest cost).
  - **`refined`**: `9,656 ms` (`digest`) + `8,469 ms` (`store_metadata`) = **18,125 ms** (**48.0%** of provider time; **+14,141 ms = 65.2%** of the `refined - base` delta).
- **Critical coupling discovered by prototyping**: naively deferring `FactMeta` (`record_family_metadata`) speeds up `async refined` by **-28.5%** (`6.80 → 4.86 s`), but **slows down `zod refined` by +16.2%** (`20.78 → 24.16 s`) and `node-forge refined` by **+12.9%** **(measured)**. Root cause: `crates/polint/src/analysis_neutral/types/provider.rs:568–601` (`DigestKeys`) looks up `mir_operation`, `cfg_block`, and `call_site` keys in `db.fact_meta()` and falls back to O(N) linear scans (`db.cfg_blocks().iter().find(...)`) when `fact_meta` is absent. Deferring deep `FactMeta` therefore **must** be paired with skipping/indexing `InMemoryDerived` digests.

---

### 5. Question 3: `feat/js-closure-copies` (`4aa6dff8`) profile and net-zero path

**Interleaved A/B CPU (`0.5.10` vs `4aa6dff8`, base plan, default 32 threads, `n = 5` on key packages, `n = 3` on small, measured):**

| Package | Runs | `0.5.10` CPU s (±%) | `4aa6dff8` CPU s (±%) | Delta | Solver vars (`0.5.10 → 4aa6dff8`) | Solver pops | Factories copied |
|---|---:|---:|---:|---:|---:|---:|---:|
| `zod` | 5 | 11.00 (±2.1%) | 12.07 (±2.4%) | **+9.7%** | 142,211 → 157,505 | 96,252 → 105,423 | 3 (101 sites on `$constructor`) |
| `async` | 5 | 2.49 (±4.5%) | 2.77 (±4.5%) | **+11.2%** | 23,504 → 32,101 | 26,216 → 33,577 | 11 (64 sites on `awaitify`, etc.) |
| `underscore` | 5 | 0.55 (±2.5%) | 0.61 (±1.1%) | **+11.5%** | 5,863 → 7,297 | 3,400 → 3,853 | 9 (13 sites on top factory) |
| `axios` | 5 | 2.23 (±3.9%) | 2.25 (±3.0%) | +1.3% | 26,785 → 27,272 | 13,066 → 13,254 | 3 (0 with distinct fn args) |
| Remaining 11 packages | 3–5 | — | — | -2.7% to +1.0% | unchanged | unchanged | **0** |

**Where the +9.7% to +11.5% goes (1T sub-step & SIGPROF diff, measured):**

- `factories()` detection during lowering adds **~0%** across all 11 packages that make no copies.
- On **`zod`** (`+957 ms`, `+12.8%` 1T):
  1. **`Solver::into_result` (`reached_bindings`)**: **+360 ms** (`219 → 579 ms`, **38%** of total slowdown). `reached_bindings` (`points_to/solver.rs:1567–1615`) calls `held.sort_by_cached_key(|b| (interner.resolve(b.call), interner.resolve(b.place)))` on every edge relaxation, taking `RwLock::read` and cloning `Arc<str>`s repeatedly. Closure copies multiply `CallBinding`s (`CopyCall`), causing `+138` `StableKeyInterner::resolve` samples, `+54` `Vec::drop`, `+43` `insertion_sort_shift_left`, and `+34` `reached_bindings` samples.
  2. **`semantic_graph::build_normalize`**: **+255 ms** (**27%**). `describe_or_copy` runs `Solve::propagate` over the whole program, discards the entire `Solve`, clones `TsValueFlows` files, and re-runs `describe_program` from scratch over 15,251 copied rows from **one** factory (`file=33`, Zod's `$constructor`: 151 rows × 101 sites = 97% of all copied rows on `zod`).
  3. **`semantic_graph::digest` + `store_metadata`**: **+153 ms** (**16%**).
  4. **`points_to` `init` (+51 ms) + `run` (+49 ms)**: **+100 ms** (**10%**). The fixpoint loop itself is only 5% of the slowdown.
- On **`async`** (`+96 ms`, `+6.8%` 1T): `+61 ms` `build_normalize`, `+24 ms` `digest`+`store_metadata`, `+91 ms` `solver::engine` (`init +14`, `run +32`, `res +23`), partially offset by `-24 ms` fewer `refined_calls` facts (`93,595 → 87,835` — higher precision shrinks downstream work).

**How to make closure copies cost nothing net (prototype results, measured):**

| Mechanism | `zod` effect | `async` effect | `axios` / `underscore` effect | Accuracy / `cmp` check |
|---|---|---|---|---|
| **1. Dense-rank `reached_bindings` + `read_view` + dense Tarjan SCC** (`PROTO_SOLVER_OPT`) | `into_result` **578 → 191 ms (-387 ms, 3.0×)** (1T, measured) | `into_result` **95 → 28 ms (-67 ms, 3.4×)** (1T, measured) | `underscore` `res` **5 → 2 ms** (1T, measured) | **100% `cmp` byte-identical** to `4aa6dff8` on all 4 packages |
| **2. Copy only factories whose sites pass ≥ 2 distinct `Token::Function` arg sets** (`PROTO_SMART_COPY`) | Copies `3 → 1` factory; `1T` total `8,130 → 7,117 ms` (with solver opt, measured) | Copies `11 → 5` factories (measured) | `axios` copies **`3 → 0`**; `underscore` `9 → 5` (measured) | Keeps **100%** of `async` **+6.6 pt** conservative precision (`74.0 → 80.6%`) and **+2.7 pt** all-tier precision; **0** wrong exact targets |
| **3. Copy only the capture-relevant slice of factory rows** (share unchanged rows) | Cuts `$constructor`'s 151 rows/copy to ~15–25 rows/copy (**estimated ~12,500 fewer rows**, saving ~250 ms) | Cuts `awaitify`'s 66 rows/copy (~40% fewer rows, estimated) | Cuts `underscore`'s 103-row factory (~60% fewer rows, estimated) | Preserves closure binding separation; must be verified with `make js-bench-compare` |
| **4. Incremental specialization inside `Solve`** (keep first `describe_or_copy` pass) | Removes thrown-away first `Solve::propagate` + `TsValueFlows::clone` (**estimated -100 to -150 ms**) | Removes thrown-away first pass (**estimated -25 ms**) | Removes thrown-away first pass on `underscore` (**estimated -5 ms**) | Byte-identical `Described` output |
| **5. Pair with `skip_ts_cfg` on `base` (-9.0% `zod`, -16.9% `pako`)** | Net CPU with copies is **~3–5% faster than `0.5.10`** (estimated from measured parts) | Net CPU with copies is **~0% to -3% vs `0.5.10`** (estimated) | `axios` **-3%**, `pako` **-17%** | `skip_ts_cfg` verified **`cmp` byte-identical** |

---

### 6. Question 4: Solver cost (`points_to` and `describe`) and algorithmic wins

Pooled 1T share on `base`: `polint.solver` = **2,120 ms** (12.0% of total; **995 ms** on `zod`), `describe_program` = **793 ms** (4.5% of total; **541 ms** on `zod`).

**`points_to` solver stats on the 5 largest packages (`base`, 1T, measured):**

| Package | Vars | Objects | Slots | Copy edges | Pops | Collapsed | Max set | Sets > 64 | `init` ms | `run` ms | `result` ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `zod` | 142,211 | 10,185 | 55,403 | 508,718 | 96,252 | 3,504 | 1,409 | 8,391 | 114 | 296 | 185 |
| `node-forge` | 87,527 | 5,445 | 26,440 | 217,199 | 47,083 | 546 | 419 | 2,027 | 78 | 61 | 75 |
| `async` | 23,504 | 2,441 | 4,438 | 75,411 | 26,216 | 1,054 | 151 | 1,890 | 14 | 27 | 42 |
| `acorn` | 21,966 | 1,178 | 4,051 | 38,369 | 13,439 | 370 | 491 | 1 | 22 | 8 | 21 |
| `axios` | 26,785 | 2,279 | 4,063 | 36,100 | 13,066 | 169 | 138 | 3 | 14 | 6 | 12 |

On `node-forge`, `async`, `acorn`, and `axios`, **`init + result` exceeds `run`** (the actual Andersen fixpoint). Even on `zod`, `init + result` (299 ms) equals `run` (296 ms).

**Specific hotspots and algorithmic wins:**

1. **`reached_bindings` (`points_to/solver.rs:1567–1615`, 5.9% of `zod` solver, 38% of closure-copy overhead)**:
   - Pre-sort unique `CallBinding`s once under `interner.read_view()`, assign `u32` ranks, and merge fixed `[u32; 4]` arrays. **Measured**: cuts `zod` `result_ms` `219 → 119 ms` (`base`) and `578 → 191 ms` (`4aa6dff8`), `cmp` byte-identical.
2. **Avoid interning throwaway `PointsToConstraint` keys (`ts/points_to.rs:635–660`, 9.1% of pooled solver) + `read_view` in `initialize` (9.4%)**:
   - `project_constraints` builds ~500k new `PointsToConstraint` strings, interns every one into `StableKeyInterner`, inserts into a `BTreeMap<String, _>`, and then `Solver::initialize` re-resolves and re-sorts them. `solve_ts_call_sites` only emits `PointsToSetFact`s for ~6,000 call sites. Passing `(source_key_id, relation_enum)` directly and formatting constraint keys lazily only for the ~6,000 selected variables removes ~500k interner writes and two full sorts (**estimated -150 to -250 ms** on `zod`, **-80 to -120 ms** on `node-forge`, byte-identical).
3. **Dense-array Tarjan SCC in `detect_solver_summary_cycle` (`solver/validate.rs:120–240`, 6.2% of pooled solver, 3.1% on `zod`)**:
   - Currently builds `BTreeMap<SemanticNodeId, BTreeSet<SemanticNodeId>>` plus `BTreeMap` `index_of`/`lowlink` and `BTreeSet` `on_stack`. Replacing with `Vec<Vec<u32>>` / `Vec<u32>` is **measured** `cmp` byte-identical and drops cycle detection from ~110 ms pooled to ~5 ms.
4. **Hash choice & propagation data structures in `Solver` (`points_to/solver.rs`, `points_to/sets.rs`)**:
   - `Solver` uses SipHash (`std::collections::HashMap`) for `slots: HashMap<(u32, u32), u32>` (`object_slot` = 4.8% on `zod`), `var_index`, `object_index`, `checked`, and `cycles_from::visits`. Switching to `foldhash` (already a `polint` dependency) removes SipHash overhead with zero order change (none of these maps are iterated for output).
   - `Var::pending: Option<Vec<u32>>` reallocates on every pop; replacing with `pending: Vec<u32>` + `in_queue: Vec<bool>` removes heap churn.
   - `ObjectSet::add_new` allocates a new `Vec` on every sparse insert; `ObjectSet::missing` runs binary search per item instead of a two-pointer merge on sorted `delta`. For `Dense` (`8,391` sets on `zod`), carrying word-wise bit-diff masks avoids sorting/deduping `Vec<u32>` deltas.
   - `add_edge` (`3.6%` on `zod`) binary-searches `edges` by indirect `var_ids[*held]` and shifts via `Vec::insert`. Keying edges by dense `u32` index (or using a small-vec + hash set above degree 16) avoids O(d) shifts.
   - **Cycle elimination (`watch_for_cycle`, line 939)**: calls `held == reached` on every copy propagation. Replacing with a cheap 64-bit set hash check (or checking only when a variable is popped ≥ 2 times) avoids O(|set|) equality scans.
   - **Worklist order**: FIFO `VecDeque` (`96,252` pops on `zod`) can be replaced with topological/RPO priority queue (`BinaryHeap` over initial copy-graph SCC order) to cut redundant pops; note that exact output stays identical whenever no budget fires (0 of 15 packages hit budget), though budget-truncated outputs would depend on order.
5. **`describe_program` (`ts/constraints/described.rs`, 7.9% of `zod` `base`)**:
   - **`TokenSet::Tree(BTreeSet<Tok>)` + single-token propagation**: `BTreeMap::insert` (16.8%) + `TokenSet::insert` (13.1%) = **29.9% of `zod` `describe`**. Because `FEW = 32` and `DENSE_SHARE = 64` (`universe / 64 ≈ 300–400` on `zod`), mid-sized sets fall into `BTreeSet`, and `propagate()` pushes one token at a time (`for token in delta { for dst in successors { self.add(dst, token) } }`). Replacing `BTreeSet` with a sorted sparse bitset `Vec<(u32, u64)>` (chunked 64-bit words) and propagating `delta` in batches (word-wise `|=`) eliminates B-tree pointer chasing and cuts `describe` work by an **estimated 30–45%** on `zod`.
   - **Pre-sizing + reusable `visited` sets**: `HashMap::insert` + `reserve_rehash` = **14.0%** of `zod` `describe`. Pre-sizing `index`, `edges`, and `slots` from `files.iter().map(|f| f.rows.len()).sum()` and reusing a `u32` visit-stamp array in `walk()`/`inherits_escaped()` instead of allocating two `HashSet::new()` per lookup removes allocator churn.

---

## Ranked levers

Every lever keeps **"One Published Crate"** (no new crates, forks, vendored copies, or side engines; `foldhash` is already in `crates/polint/Cargo.toml`).

| Rank | Lever | Plans helped | Gain | Cost | Risk | Files touched | Proof of byte-identical output |
|---:|---|---|---|---|---|---|---|
| 1 | **Skip `InMemoryDerived` full-fact `output_digest` + defer deep `FactMeta` (`store_metadata`)** (and index `DigestKeys` from stores, not `fact_meta`) | `base`, `refined`, `typed` | **-20% to -48% CPU** (`refined` **-48%** provider time, `base` **-25%** provider time; **estimated** from measured 1T `digest`+`store_metadata` share and measured `defer_meta` on `base` `-6% to -16%` and `async refined` `-28.5%`) | Medium (extend PR #131's lazy-metadata pattern to deep providers; keep eager digest/meta behind `polint inspect` / validation flag) | Medium (must fix `types/provider.rs::DigestKeys` linear fallback first, and verify `call_cache` + `polint inspect` tests) | `crates/polint/src/core/db.rs`, `crates/polint/src/analysis_kernel/mod.rs`, `crates/polint/src/analysis_neutral/{types,data_flow,evidence,cfg}/provider.rs`, `crates/polint/src/analysis/semantic_graph/provider.rs` | `cmp` all 15 `base` + `refined` + `typed` fact dumps; full `cargo test` incl. `polint inspect` and `call_cache` tests |
| 2 | **Make `polint.evidence` demand-only (skip unless evidence/slicing requested)** | `refined`, `typed` | **-11.4% to -22.5% CPU** on `refined` (**measured**: `async` -22.5% ±0.9%, `node-forge` -14.0% ±2.7%, `zod` -12.1% ±1.6%, `pako` -11.4% ±2.5%; **-20% peak RSS** on `zod`) | Low (remove `"polint.evidence"` from `DATAFLOW_SEEDS`; keep for `polint inspect` / explicit evidence queries) | Low (zero public SDK views or rules read `evidence_nodes`/`evidence_edges`) | `crates/polint/src/analysis_kernel/provider.rs` | `cmp` all 15 `refined` + `typed` dumps (verified byte-identical in prototype) + SDK dataflow tests |
| 3 | **Skip TS/JS CFG lowering on `base` (`!control_or_data_flow_requested`)** | `base` | **-9.0% to -16.9% CPU** on `base` (**measured**: `pako` -16.9% ±1.9%, `node-forge` -9.7% ±0.5%, `zod` -9.0% ±1.5%, `async` -1.4% ±6.7%) | Very low (1-line predicate change matching existing Go skip) | Very low (zero `base` providers read `cfg_nodes`/`cfg_blocks`/`cfg_edges`) | `crates/polint/src/analysis_neutral/cfg/provider.rs`, `crates/polint/src/analysis_kernel/provider.rs` | `cmp` all 15 `base` dumps (verified byte-identical in prototype) + `cargo test` |
| 4 | **Eliminate `StableSymbolKey` / `StableReferenceKey` allocation churn + reuse Oxc parse in `ts/symbol_graph.rs`** | `base`, `refined`, `typed` | **-8% to -14% CPU** on `base`, **-3% to -6%** on `refined`, **-30 to -50 MB RSS** on `zod` (**estimated** from 23.1% `symbol_graph` share where >50% is key formatting/interning) | Medium (write keys into thread-local `String` buffer; cache each symbol's key string once instead of re-formatting per reference; keep single pass per file) | Low (key text format unchanged; pure allocation removal) | `crates/polint/src/analysis_neutral/symbol_graph/stable_id.rs`, `crates/polint/src/analysis_neutral/symbol_graph/model.rs`, `crates/polint/src/ts/symbol_graph.rs` | `cmp` all 15 dumps + `StableSymbolKey` / `StableReferenceKey` golden key unit tests |
| 5 | **Points-to solver cleanup: dense-rank `reached_bindings`, lazy constraint keys, `foldhash`, dense Tarjan SCC, reusable `pending`** | `base`, `refined`, `typed`, `4aa6dff8` | **-3% to -6% CPU** on `0.5.10` (`zod` `result_ms` `219 → 119 ms`, **measured**); **-5% to -8% CPU** on `4aa6dff8` (`zod` `result_ms` `578 → 191 ms`, `async` `95 → 28 ms`, **measured**) | Low–Medium | Very low (no change to solve order or fixed point) | `crates/polint/src/analysis_neutral/points_to/{solver.rs,sets.rs}`, `crates/polint/src/ts/points_to.rs`, `crates/polint/src/analysis_neutral/solver/validate.rs` | `cmp` all 15 dumps (verified byte-identical for `reached_bindings` + `read_view` + dense Tarjan SCC in prototype) |
| 6 | **Cap/batch Rayon `StableKeyInterner::resolve` contention (`read_view` per worker chunk + default thread cap)** | `base`, `refined`, `typed` | **-20% to -35% total CPU** on 32-core hosts with equal or faster wall time (**measured** 8T vs 32T: `zod base` 8.70 vs 10.93 s, `node-forge base` 4.59 vs 6.66 s, `async base` 1.71 vs 2.41 s) | Low (take one `read_view()` per rayon chunk/batch; avoid spawning 32-way contention on small loops) | Low (deterministic outputs stay identical) | `crates/polint/src/internal_core/stable_key.rs`, `crates/polint/src/analysis_api/digest.rs`, `crates/polint/src/core/db.rs` | `cmp` dumps at 1, 4, 8, 32 threads |
| 7 | **`describe_program` chunked sparse bitset `Vec<(u32, u64)>` + batch propagation + pre-sized tables** | `base`, `refined`, `typed`, `4aa6dff8` | **-2.5% to -3.5% CPU** on `zod` `base` (30–45% of `describe_program`'s 7.8% share, **estimated**) | Medium | Low (preserve ascending `Tok` iteration order) | `crates/polint/src/ts/constraints/described.rs` | `cmp` all 15 dumps + `described` unit tests |
| 8 | **Closure copies: distinct-callable filter + capture-slice copying + in-place `Solve` specialization** | `4aa6dff8` | Drops `4aa6dff8` overhead from **+9.7–11.5%** to **~0–2%** alone (**measured** distinct-callable filter + solver opt: `axios` -3.0%, `zod` +4.5%, `async` +6.1%; capture-slice + in-place `Solve` **estimated** to remove remaining +4–6%) | Medium | Low–Medium (changes copied set; must keep recall/precision neutral or better) | `crates/polint/src/ts/constraints/{copies.rs,described.rs,lower/factories.rs}` | `make js-bench-compare` (0 wrong exact targets, 0 lost edges, keep `async` +6.6 pt conservative precision) |
| 9 | **Avoid second MIR points-to solve in `polint.type_value_alias` when only `control_flow`/`dataflow` needs alias/type facts** | `refined`, `typed` | **-1.5% to -3% CPU** on `refined` (`ts_js_facts` 904 ms + `points_to` 259 ms + `alias_answers` 238 ms, **estimated** after Lever 1 removes the 3.98 s digest+meta) | High (unify alias queries over `polint.solver` or compute on demand) | Medium (must preserve `ControlFlow` guard alias answers) | `crates/polint/src/analysis_neutral/types/{provider.rs,ts_js.rs}`, `crates/polint/src/analysis_neutral/aliases/provider_stack.rs` | `cmp` all 15 `refined` dumps + `policy_queries` control-flow/dataflow test suite |
| 10 | **Persistent TypeScript sidecar / project reuse for `typed` plan** | `typed` | Saves **450–800 ms** `node` startup per small package (up to **50%** of `typed` on small packages, **estimated** from measured 454–835 ms `ts.types` wall times) | Medium (cross-run sidecar cache already exists for warm runs; cold still pays `tsc` parse+check) | Low | `crates/polint/src/ts/types/{client.rs,process.rs}` | `cmp` all 15 `typed` dumps |

---

## Top 3 next tasks (one PR each)

1. **PR 1 — Skip redundant TS CFG on `base` and make `polint.evidence` demand-only (Levers 2 + 3)**
   - **Changes**: in `crates/polint/src/analysis_neutral/cfg/provider.rs`, skip TS/JS CFG lowering when `!derived_relations && !requests_per_point_domain_facts()` (matching Go); in `crates/polint/src/analysis_kernel/provider.rs`, remove `"polint.evidence"` from `DATAFLOW_SEEDS` so it runs only when an explicit evidence/slicing consumer requests it.
   - **Measured gain**: **-9% to -17% CPU** on `base`, **-11% to -23% CPU** on `refined`, **-20% peak RSS** on `zod refined`.
   - **Verification**: `cmp` byte-identical on all 15 `base` and `refined` dumps; `cargo test --workspace --all-features --locked`.

2. **PR 2 — Defer deep `FactMeta` and skip `InMemoryDerived` full-fact `output_digest` on rule checks (Lever 1)**
   - **Changes**: replace `DigestKeys`'s `fact_meta()` lookup and linear-scan fallback in `crates/polint/src/analysis_neutral/types/provider.rs` with direct O(1) store indexes; extend PR #131's lazy `FactMeta` deferral in `crates/polint/src/core/db.rs` to all `InMemoryDerived` providers during normal rule checks and dumps (materializing on demand for `polint inspect` and validation tests); skip full-fact `output_digest` hashing on `InMemoryDerived` providers when no cache reads the digest.
   - **Expected gain**: **-20% to -48% CPU** on `refined` and **-15% to -25% CPU** on `base` **(estimated from measured 1T sub-step shares and partial prototype)**.
   - **Verification**: `cmp` byte-identical on all 15 `base`, `refined`, and `typed` dumps; verify `polint inspect` and `call_cache` integration tests remain green.

3. **PR 3 — Points-to solver fast path: dense-rank `reached_bindings`, `foldhash`, `read_view`, dense Tarjan SCC, and lazy constraint keys (Lever 5)**
   - **Changes**: rank unique `CallBinding`s once under `interner.read_view()` in `crates/polint/src/analysis_neutral/points_to/solver.rs` and propagate fixed `[u32; 4]` arrays; switch `Solver`'s internal maps to `foldhash` and reuse `pending` buffers; replace `BTreeMap`/`BTreeSet` in `crates/polint/src/analysis_neutral/solver/validate.rs::detect_solver_summary_cycle` with dense `Vec<u32>`; avoid interning throwaway `PointsToConstraint` keys in `crates/polint/src/ts/points_to.rs::project_constraints`.
   - **Measured gain**: `zod` `into_result` **-46%** (`219 → 119 ms`) on `0.5.10` and **-67%** (`578 → 191 ms`) on `feat/js-closure-copies`; unblocks landing closure copies with near-zero net CPU cost (especially paired with PR 1).
   - **Verification**: `cmp` byte-identical on all 15 dumps on both `main` and `feat/js-closure-copies`; `make js-bench-compare` shows 0 wrong exact targets and 0 lost edges.
