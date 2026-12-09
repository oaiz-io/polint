# polint 0.5.10 Profile on a Real Consumer Rule Pack (OAIZ Monorepo)

## TL;DR

1. **Ice-cold is still 91–96% compilation** (measured): fresh rule-host build takes 216.13 s wall / 520.91 CPU-s (3,635 MiB peak RSS); `polint 0.5.10` alone takes 121.7 s of 160.3 s on a quiet build (76%).
2. **Engine work dominates `full_edit` (65% of wall) and is half of `full_warm` (54%)** (measured): OAIZ grew to 20,280 files (111 MiB) and 34 check rules, pushing JSON layer blobs to 338.3 MiB.
3. **Two new single-threaded engine hotspots cost ~0.8–1.0 s (estimated) on every full run**: `infer_go_module_roots` runs `canonicalize`/`readlink` on 9,057 Go files instead of 516 directories (3.9–4.2% total CPU), and `apply_ignores` comment-lexes 99.85% of files that contain no `polint-ignore` (2.8% total CPU).
4. **L5 prototype (zero-dep binary layers + 128-bit word hash) gives byte-identical output** (measured via `cmp`): cuts layer blobs by 66% (338.3 → 115.4 MiB), cuts full warm wall by 14.0% (−0.92 s, −0.97 CPU-s), cold by 9.8% (−1.15 s), and edit by 11.9% (−1.02 s).
5. **Top 3 next PRs**: (1) `apply_ignores` pre-filter + `infer_go_module_roots` directory memo, (2) L5 binary layer cache + orphan blob cleanup, (3) skip metrics layer persistence on syntax-level checks (1.80 s on every full edit).

---

## 1. Method

### Environment and Workload

| Item | Value |
|---|---|
| Host | `hermes-ax102`, Linux 6.8.0-151 x86_64, 32 logical CPUs |
| Foreign host load during runs | 46–198 (measured via `uptime`); wall time is noisy, so CPU-s is the primary metric |
| Engine under test | `polint` 0.5.10 (`origin/main` @ `df3d33b7`, includes #167 `946c1dbf`), built `--release` |
| Consumer tree (scratch worktree) | `oaiz-io/oaiz` `origin/main` @ `5df83d59c8`, `.polint/rules/Cargo.toml` pointed at local `polint` 0.5.10; zero OAIZ rule edits |
| Rust toolchain | `rustc 1.100.1` (from OAIZ `rust-toolchain.toml`) for rule host; `rustc 1.95.0` for driver |
| Concurrency | `POLINT_JOBS=4` (matches #130's 4-job envelope, standard 4-vCPU CI, limits SMT contention) |
| Full repo workload | `polint check --format json --fail-on none` — 20,280 files, 111 MiB (9,057 Go / 60 MiB, 11,223 TS / 51 MiB), 34 check rules, 1,018 diagnostics (measured) |
| `core` profile workload | `polint check --profile core --baseline --new-only --format json --fail-on none core/internal` — 5,075 Go files / 38 MiB, 20 rules, 0 new diagnostics (measured) |
| Edit-loop mutation | Append `// perf6-edit-loop-marker` to 1 p75 Go file (`core/internal/common/filetypes/dropped_file.go`, 9,310 B) and 1 p75 TS file (`apps/web-app/src/features/apps/components/__tests__/give-app-access-dialog.test.tsx`, 9,008 B), restored between rounds |

### Profiling and Measurement Rules

- `perf` is blocked on this host (`kernel.perf_event_paranoid = 4`) and `valgrind` is not installed.
- **Time and memory**: `/usr/bin/time -v` records User CPU-s, System CPU-s, Wall-s, and exact Peak RSS (`ru_maxrss`).
- **Phase split**: `RUST_LOG="polint::kernel::stage=info,polint::rules=info,polint::kernel=info"` records kernel timestamps, per-provider stage milliseconds, and per-rule milliseconds. Fresh builds use `cargo build --release --jobs 4 --timings`.
- **CPU function profiles**: A lightweight `LD_PRELOAD` `ITIMER_PROF` sampler (`1000 Hz` for rule host, `500 Hz` for `rustc`) collects multi-threaded CPU-time samples (immune to wall-clock preemption) on a separate profiling build (`-C force-frame-pointers=yes -C debuginfo=1`, full `--release` optimization). Addresses resolve via `addr2line -f -C` and `readelf --dyn-syms` for stripped `libc.so.6`. Profiling runs are kept separate from timing runs.
- **Repeats and noise bands**: Analysis tiers use 5 rounds; A/B comparisons (L5 and L6) alternate arm order per round (`A, B`, then `B, A`). All headline numbers report `median [min..max]`. Every number is marked **(measured)** or **(estimated)**.
- **Output identity**: Every run compares `--format json` stdout byte-for-byte with `cmp -s`.

### Context: Changes Since #130 (v0.4.1–0.4.3 → v0.5.10)

| PR | Version | Effect on OAIZ workload |
|---|---|---|
| #131 | 0.4.3 | Metrics-trigger cliff closed for syntax-level checks; Go canonical projection skipped for metrics-only checks |
| #132 | 0.4.4 | Cost-ordered rule dispatch (`LongestFirst`) from cached per-rule timings; removes random warm rules-phase delay |
| #133 | 0.5.0 | Deep Go analysis added; `LAYER_CACHE_PAYLOAD_MAX_BYTES` raised 64 → 256 MiB (OAIZ Go layer is now 161 MiB) |
| #136, #138, #139, #156–#160, #167 | 0.5.1–0.5.10 | JS/TS call graph & package graphs added and sped up; none of OAIZ's 40 rules request deep capabilities, but `polint` crate source grew to 538 `.rs` files / 313,549 lines (~151,937 non-test lines, measured) |
| #140 | 0.5.4 | Bounds rule-host disk usage (`POLINT_RULES_TARGET_MAX_MB` / `POLINT_CACHE_STORE_MAX_MB`), lighter dev hosts |
| Policy (2026-11-26) | — | **One Published Crate**: consumers depend only on `polint` (plus `polint-macros`); no new published or internal workspace crates |

---

## 2. Measured Profile (polint 0.5.10)

### 2.1 Tier Summary (all numbers measured)

| Workload / Tier | Rounds | Wall s (median [min..max]) | CPU s (median [min..max]) | User / Sys CPU s | Peak RSS MiB | Notes |
|---|---:|---:|---:|---:|---:|---|
| Fresh rule-host build (`cargo --release -j4`, warm registry) | 3 | 216.13 [193.32..346.01] | 520.91 [500.40..551.17] | 494.4 / 26.5 | 3,635 | Shared by both workloads; quiet `--timings` build was 160.33 s / 469.45 CPU-s |
| Full repo / **ice-cold** (end-to-end) | 1 | 196.51 | 550.24 | 521.1 / 29.2 | 3,657 | Build ~179 s (91%) + cold analysis 17.5 s (9%) |
| `core` / **ice-cold** (end-to-end) | 1 | 144.38 | 456.46 | 432.6 / 23.9 | 3,650 | Build ~138.4 s (96%) + cold analysis 6.0 s (4%) |
| Full repo / **cold** | 5 | 12.96 [11.67..16.44] | 30.43 [29.04..34.35] | 26.31 / 4.10 | 1,032 [1,026..1,038] | Fresh `.polint/cache`; builds 649 MiB cache |
| Full repo / **warm** | 5 | 8.44 [6.42..9.16] | 18.03 [14.03..18.72] | 15.84 / 2.16 | 914 [905..921] | Under lower load in L5 A/B: 6.55 s wall / 14.73 CPU-s |
| Full repo / **edit** (1 Go + 1 TS) | 5 | 8.95 [8.84..9.19] | 18.97 [18.69..19.51] | 15.61 / 3.36 | 1,065 [1,054..1,066] | Peak RSS exceeds cold (1,065 vs 1,032 MiB) |
| `core` / **cold** | 5 | 7.98 [7.42..8.34] | 20.71 [20.22..21.06] | 18.79 / 1.92 | 504 [491..509] | Fresh `.polint/cache`; 112.5 MiB Go layer |
| `core` / **warm** | 5 | 4.15 [3.97..4.88] | 9.51 [9.11..11.06] | 8.38 / 1.10 | 578 [576..580] | **+74 MiB higher RSS than cold** due to 112.5 MiB JSON read buffer |
| `core` / **edit** (1 Go + 1 TS) | 5 | 4.38 [4.34..4.45] | 10.25 [10.14..10.53] | 8.75 / 1.47 | 517 [514..519] | Only Go file is in `core/internal` scope |

### 2.2 Phase Split (median wall seconds, measured)

#### Ice-Cold Build Breakdown (`cargo build --release --jobs 4 --timings`, 251 units, measured)

| Build Phase | Wall s | Share of Build | Details |
|---|---:|---:|---|
| 248 dependency crates (`oxc_*`, `regex`, `clap`, `tree-sitter`, etc.) | 37.0 s (start 0.0 → end 37.0 s) | 23.1% | 18 `oxc_*` units sum to 33.4 s; `oxc_parser` 11.5 s, `regex-automata` 9.4 s, `oxc_ast` 7.0 s, `clap_builder` 6.6 s |
| `polint 0.5.10` library crate | 121.7 s (start 32.1 → end 153.8 s) | 75.9% | Sole compiling crate for 116.7 s (73% of build); peak `rustc` RSS 3,658 MiB |
| `oaiz-polint-rules` pack binary | 6.5 s (start 153.7 → end 160.3 s) | 4.1% | Consumer rule pack compiles fast |
| **Total build makespan** | **160.3 s** (469.5 CPU-s, 2.93/4 avg cores) | **100%** | 3-round interleaved median under higher load: 216.13 s / 520.91 CPU-s |

#### Analysis Phase Split (5-round medians, wall seconds, measured)

| Workload / Tier | Driver Startup | Source Load | Pre-Source Gap | `go.syntax` | `ts.syntax` | `metrics` | Rules Phase | Report Tail | Total Wall |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Full / **cold** | 0.12 | 0.46 | 0.55 | 3.56 | 1.22 | 1.74 | 4.00 | 0.65 | 12.96 |
| Full / **warm** | 0.14 | 0.54 | 0.65 | 0.96 | 0.58 | 0.49 | 3.90 | 0.72 | 8.44 |
| Full / **edit** | 0.11 | 0.44 | 0.55 | 1.27 | 0.98 | 1.80 | 3.14 | 0.58 | 8.95 |
| `core` / **cold** | 0.15 | 0.29 | 0.36 | 3.33 | 0.00 | 0.00 | 3.68 | 0.23 | 7.98 |
| `core` / **warm** | 0.12 | 0.18 | 0.28 | 0.58 | 0.00 | 0.00 | 2.78 | 0.18 | 4.15 |
| `core` / **edit** | 0.12 | 0.19 | 0.28 | 0.88 | 0.00 | 0.00 | 2.74 | 0.17 | 4.38 |

*Note: Individual column medians do not sum exactly to total median wall due to per-round variance and `0.01 s` `polint.source`/`module_graph`/`symbol_graph` stubs.*

#### Cache Footprint and Read/Write Cost Breakdown (measured)

- **On-disk `.polint/cache` (full repo)**: **649 MiB** total — `analysis/` per-file JSON **305 MiB** (20,280 files), `layers/blobs/` JSON **338.3 MiB** (Go **161 MiB**, metrics **99 MiB**, TS **80 MiB**), `layers/manifests/` JSON **5.33 MiB** (2.3 + 1.8 + 1.4 MiB).
- **On-disk `.polint/cache` (`core`)**: `layers/blobs/` Go JSON **112.5 MiB**, manifest **0.77 MiB**.
- **Warm cache read**: 100% of `go.syntax` (0.96 s full / 0.58 s core), `ts.syntax` (0.58 s full), and `metrics` (0.49 s full) = **2.03 s** on full warm (1.66 s in the lower-load L5 A/B baseline). From the L5 prototype delta, JSON decode + UTF-8 check + byte-wise FNV-1a verification account for at least **0.91 s** of that 1.66 s (**55%**, measured); the rest is fact-struct pushes into `AnalysisDb`.
- **Cold cache write**: From the L5 cold delta, serializing + FNV-hashing + writing the 338.3 MiB layer blobs accounts for **≥ 1.15 s** on full cold (Go −0.53 s, TS −0.34 s, metrics −0.26 s, measured), plus **3.94% of total cold CPU** in `rustix::openat` + `renameat` writing 20,280 per-file JSON entries (measured).
- **Edit cache miss**: Editing 1 Go + 1 TS file misses all 3 layers. Go and TS restore 20,278 per-file JSON entries and rewrite 241 MiB of layer JSON (`go` 1.27 s, `ts` 0.98 s); `metrics` runs the full cold-miss path (canonical context + key + 99 MiB JSON write = **1.80 s**). Stale blobs are never deleted, adding **+338 MiB/edit** on full repo (+113 MiB/edit on `core`).

### 2.3 Top 15 Functions by CPU (all measured, `ITIMER_PROF` self CPU %)

#### Ice-Cold (`rustc` across all 250 invocations, 183,822 samples, 0 dropped)

| # | Self CPU | Function |
|---:|---:|---|
| 1 | 2.45% | `libc.so.6![internal SIMD mem*/str*]` |
| 2 | 1.66% | `__libc_free` |
| 3 | 1.38% | `<rustc_middle::ty::context::CtxtInterners>::intern_ty` |
| 4 | 1.37% | `llvm::removeUnreachableBlocks` |
| 5 | 0.95% | `__libc_malloc` |
| 6 | 0.95% | `llvm::InstCombinePass::run` |
| 7 | 0.92% | `llvm::BasicAAResult::alias` |
| 8 | 0.92% | `llvm::InstCombinerImpl::prepareWorklist` |
| 9 | 0.75% | `llvm::SparseSolver<...>::visitInst` |
| 10 | 0.71% | `<rustc_middle::ty::context::CtxtInterners>::intern_predicate` |
| 11 | 0.70% | `llvm::GlobalOptPass::run` |
| 12 | 0.61% | `llvm::ScalarEvolution::getAddExpr` |
| 13 | 0.56% | `llvm::AnalysisManager<llvm::Function>::getResultImpl` |
| 14 | 0.56% | `<rustc_type_ir::binder::ArgFolder<...>>::fold_ty` |
| 15 | 0.55% | `llvm::ScalarEvolution::getRangeRef` |

#### Full Repo — Cold (40,519 samples), Warm (32,145 samples), Edit (25,847 samples)

| # | Full Cold (Self %) | Full Warm (Self %) | Full Edit (Self %) |
|---:|---|---|---|
| 1 | `12.30%` `oaiz::go_source::mask_go_source` | `22.50%` `oaiz::go_source::mask_go_source` | `17.72%` `oaiz::go_source::mask_go_source` |
| 2 | `5.94%` `libc![SIMD mem*/str*]` | `4.96%` `libc![SIMD mem*/str*]` | `8.67%` `libc![SIMD mem*/str*]` |
| 3 | `4.28%` `ts_node__child` *(Go 4-walk)* | `4.76%` `regex_automata::hybrid::find_fwd` | `4.94%` `Digest::from_parts` *(FNV-1a)* |
| 4 | `3.55%` `libc![malloc/free]` | `4.00%` `libc![malloc/free]` | `4.29%` `libc![malloc/free]` |
| 5 | `3.37%` `libc!readlink` *(go.mod infer)* | `3.90%` `libc!readlink` *(go.mod infer)* | `4.19%` `libc!readlink` *(go.mod infer)* |
| 6 | `3.12%` `Digest::from_parts` *(FNV-1a)* | `2.98%` `Digest::from_parts` *(FNV-1a)* | `3.71%` `regex_automata::hybrid::find_fwd` |
| 7 | `2.60%` `regex_automata::hybrid::find_fwd` | `2.96%` `oaiz::go_source::function_bodies` | `3.07%` `libc!read` |
| 8 | `2.08%` `rustix::fs::at::openat` | `2.79%` `polint::ignores::apply_ignores` | `2.26%` `oaiz::go_source::function_bodies` |
| 9 | `1.86%` `rustix::fs::at::renameat` | `2.62%` `libc!read` | `2.15%` `core::slice::memchr_aligned` |
| 10 | `1.78%` `libc![stripped]` | `2.23%` `oaiz::go_source::parse_structs` | `2.14%` `polint::ignores::apply_ignores` |
| 11 | `1.71%` `ts_lex` | `2.15%` `core::slice::memchr_aligned` | `1.92%` `libc![stripped]` |
| 12 | `1.66%` `oaiz::go_source::function_bodies` | `2.15%` `regex::BoundedBacktracker::search_imp` | `1.72%` `serde_json::ser::format_escaped_str` |
| 13 | `1.45%` `libc!statx` | `1.89%` `oaiz::go_source::parse_functions` | `1.58%` `regex::BoundedBacktracker::search_imp` |
| 14 | `1.44%` `ts_parser_parse` *(11.4% incl)* | `1.62%` `core::str::converts::from_utf8` | `1.49%` `oaiz::go_source::parse_structs` |
| 15 | `1.41%` `serde_json::ser::format_escaped_str` | `1.61%` `serde_json::SliceRead::parse_str` | `1.44%` `libc!statx` |

#### `core` Profile — Cold (21,805 samples), Warm (22,697 samples), Edit (13,960 samples)

| # | `core` Cold (Self %) | `core` Warm (Self %) | `core` Edit (Self %) |
|---:|---|---|---|
| 1 | `19.37%` `oaiz::go_source::mask_go_source` | `32.04%` `oaiz::go_source::mask_go_source` | `29.99%` `oaiz::go_source::mask_go_source` |
| 2 | `5.20%` `ts_node__child` *(Go 4-walk)* | `5.01%` `regex_automata::hybrid::find_fwd` | `5.38%` `libc![SIMD mem*/str*]` |
| 3 | `4.72%` `libc![SIMD mem*/str*]` | `4.37%` `oaiz::go_source::function_bodies` | `5.32%` `regex_automata::hybrid::find_fwd` |
| 4 | `3.68%` `regex_automata::hybrid::find_fwd` | `4.18%` `libc![SIMD mem*/str*]` | `4.10%` `libc!readlink` *(go.mod infer)* |
| 5 | `2.78%` `libc!readlink` *(go.mod infer)* | `3.75%` `libc!readlink` *(go.mod infer)* | `4.01%` `oaiz::go_source::function_bodies` |
| 6 | `2.62%` `libc![malloc/free]` | `3.52%` `libc![malloc/free]` | `3.44%` `libc!read` |
| 7 | `2.55%` `oaiz::go_source::function_bodies` | `3.26%` `core::slice::memchr_aligned` | `2.99%` `regex::BoundedBacktracker::search_imp` |
| 8 | `2.41%` `ts_lex` | `3.26%` `regex::BoundedBacktracker::search_imp` | `2.97%` `libc![malloc/free]` |
| 9 | `2.20%` `ts_parser_parse` *(15.7% incl)* | `3.04%` `libc!read` | `2.94%` `Digest::from_parts` *(FNV-1a)* |
| 10 | `1.96%` `regex::BoundedBacktracker::search_imp` | `1.78%` `oaiz::go_source::parse_functions` | `2.79%` `core::slice::memchr_aligned` |
| 11 | `1.85%` `Digest::from_parts` *(FNV-1a)* | `1.41%` `polint::ignores::apply_ignores` | `1.69%` `oaiz::go_source::parse_functions` |
| 12 | `1.80%` `stack__iter` *(tree-sitter)* | `1.41%` `core::str::converts::from_utf8` | `1.30%` `libc!statx` |
| 13 | `1.70%` `core::slice::memchr_aligned` | `1.40%` `Digest::from_parts` *(FNV-1a)* | `1.24%` `polint::ignores::apply_ignores` |
| 14 | `1.52%` `core::str::converts::from_utf8` | `1.30%` `oaiz::go_source::LineIndex::new` | `1.20%` `core::str::converts::from_utf8` |
| 15 | `1.46%` `libc!read` | `1.27%` `libc!statx` | `1.18%` `libc!open64` |

#### Root Cause of the Two Newly Discovered Engine Hotspots

1. **`libc!readlink` (3.37–4.19% of total CPU, explains the 0.55–0.65 s `pre_source_gap`)**: Stack attribution on `full_warm` shows **63%** (789/1,254 samples) comes from `GoAnalysisConfig::from_settings_files` → `infer_go_module_roots` (`crates/polint/src/go/lifecycle.rs:320`), which calls `repo_file_exists` → `std::fs::canonicalize()` on every ancestor of every Go file individually — **9,057 Go files that live in only 516 unique directories (17.6× redundant)** (measured; 5,075 files in 458 dirs on `core`, 11.1× redundant). Another **30%** (382/1,254) comes from `input_snapshot::file_digest_component` calling `canonicalize()` per input file.
2. **`polint::ignores::apply_ignores` (2.79% of total `full_warm` CPU, explains most of the 0.58–0.72 s `report_tail`)**: `collect_file_directives` (`crates/polint/src/ignores.rs:374`) runs `first_code_line` and `scan_comments` single-threaded over all 20,280 files (111 MiB). Only **30 of 20,357 source files (0.15%, measured)** contain the string `"polint-ignore"`. A `file.source.contains(DIRECTIVE_PREFIX)` guard skips 99.85% of files with zero semantic change.

### 2.4 Slowest Rules (5-round medians in ms, measured)

| Rank | Rule ID | Full Cold | Full Warm | Full Edit | `core` Cold | `core` Warm | `core` Edit |
|---:|---|---:|---:|---:|---:|---:|---:|
| 1 | `local/backend-endpoint-authority` | 3,500 [3,015..4,295] | 3,862 [3,012..4,472] | 3,128 [3,079..3,222] | 3,542 [3,446..3,860] | 2,778 [2,642..3,286] | 2,737 [2,681..2,797] |
| 2 | `local/backend-gorm-adapter-tests` | 1,627 [1,427..1,987] | 1,986 [1,404..2,363] | 1,456 [1,413..1,530] | 1,473 [1,371..1,571] | 1,182 [1,108..1,403] | 1,119 [1,089..1,232] |
| 3 | `local/backend-clickhouse-query-ownership` | 1,073 [1,032..1,225] | 1,367 [1,008..1,756] | 1,040 [1,008..1,069] | 1,330 [1,319..1,519] | 1,050 [1,010..1,259] | 1,029 [980..1,109] |
| 4 | `local/backend-domain-tests` | 1,143 [940..1,419] | 1,335 [953..1,592] | 955 [952..1,043] | 1,036 [1,003..1,142] | 849 [847..1,034] | 836 [793..859] |
| 5 | `local/backend-http-handler-tests` | 764 [692..895] | 806 [646..1,054] | 659 [636..668] | 829 [767..868] | 662 [636..768] | 607 [597..656] |
| 6 | `local/frontend-api-client-imports` | 558 [532..695] | 675 [515..899] | 544 [524..584] | — | — | — |
| 7 | `local/backend-json-tags` | 441 [399..632] | 534 [407..614] | 429 [415..462] | 370 [326..421] | 266 [242..327] | 249 [236..286] |
| 8 | `local/actor-handler-inputs` | 450 [431..482] | 508 [391..525] | 392 [380..416] | — | — | — |
| 9 | `local/backend-integration-tenant-isolation-tests` | 315 [290..392] | 354 [300..398] | 301 [279..309] | 386 [361..423] | 298 [270..352] | 283 [272..319] |
| 10 | `local/backend-no-process-exec` | 268 [248..301] | 302 [250..329] | 267 [265..271] | 328 [315..336] | 265 [246..287] | 248 [240..272] |

*Note: #132's cost-ordered dispatch works as designed: `local/backend-endpoint-authority` starts immediately on warm and edit runs (e.g. `full_edit` rules phase is 3.14 s vs rule time 3.13 s — zero scheduling slack). Its 3.1–3.8 s runtime is consumer Go text scanning (`mask_go_source`, 22.5–32.0% of total CPU), outside polint.*

---

## 3. Re-Check of #130 Levers and "Next Targets" Against 0.5.10

### 3.1 Levers L1–L7 Re-Check

| Lever | Still Applies in 0.5.10? | What Changed Since #130 | Gain Now |
|---|---|---|---|
| **L1** Prebuilt engine + thin SDK | **Yes, with constraint change** | **One Published Crate** (2026-11-26) forbids a separate `polint-sdk` crate. L1 must use Cargo feature gating inside `polint` (e.g. `default-features = false, features = ["sdk"]`). Also, OAIZ's pack now directly depends on `oxc_parser`/`oxc_ast` (18 units, 33.4 s sum) + `regex`, raising OAIZ's thin-SDK floor from ~22 s to ~35–45 s (estimated). Meanwhile `polint` compile grew to 121.7 s / 3,658 MiB RSS (measured). | Fresh build ~160–216 s → ~35–50 s **(estimated)**; per-release rebuild ~128 s → ~10–15 s **(estimated)**; compile RSS 3.66 GiB → <0.8 GiB **(estimated)** |
| **L2** Whole-run rule memoization | **No (still killed)** | Blocker grew: **5 non-test OAIZ rule files** now call `std::fs` directly (`clickhouse_query_ownership`, `frontend_tokens`, `go_source`, `no_process_exec`, `production_test_imports`, measured — up from 4). | Unsound without a rule-purity contract; warm rules phase is 2.8–3.9 s (measured) |
| **L3** Per-file rule caching | **No (still parked)** | Edit penalty over warm is still kernel cache work (`+0.51 s` full, `+0.23 s` core, measured), not rule execution; bounding rules are cross-file (`endpoint-authority` collects routes globally). | ~0 s on OAIZ **(measured mechanism)** |
| **L5** Binary layer cache + fast hash | **Yes — bigger than in #130** | Layer blobs grew 1.8× since September (188 → **338.3 MiB** JSON on full repo, 61.5 → **112.5 MiB** on `core`, measured). 94% of `Digest::from_parts` warm CPU is byte-wise FNV-1a on layer blobs, plus 1.6% in `from_utf8`. **Prototyped and measured below.** | **Measured (full):** warm −0.92 s (−14.0%, −0.97 CPU-s), cold −1.15 s (−9.8%), edit −1.02 s (−11.9%), disk −65.9%. **Measured (`core`):** warm −0.33 s (−8.3%), cold −0.41 s (−6.7%), edit −0.20 s (−4.7%) |
| **L6** ThinLTO off (`CARGO_PROFILE_RELEASE_LTO=off`) | **Yes (still a trade, bigger build win)** | Build win grew from −22% (0.4.2) to **−42.7% wall / −39.3% CPU-s** (measured below) as `polint` grew. Runtime regression is +4.0% to +18.9% (measured). Still a knob for ephemeral CI, not a default. | **Measured:** build −92.3 s wall / −204.8 CPU-s; runtime +0.57 s `core` warm (+14.1%), +2.23 s full cold (+18.4%). Break-even ~160 warm `core` runs / ~290 warm full runs |
| **L7** Engine crate split | **No (blocked + weak ceiling)** | **Blocked by One Published Crate** (forbids internal workspace crates that `polint` depends on). Also, 469.5 CPU-s ÷ 4 jobs = 117.4 s theoretical floor, capping max gain at ≤43 s (27%, measured ceiling) — less than L6's free −92.3 s. | Blocked by policy; ≤43 s ceiling **(measured ceiling)** |

### 3.2 L5 Prototype Results (5 Interleaved Rounds, Byte-Identical via `cmp`, Measured)

Prototype: zero-dependency binary `serde` codec (`PLB1`, 1-byte inline field-key dictionary, LEB128 varints, sentinel-terminated structs for `skip_serializing_if` & `serde_json::Value` support) + 128-bit word-at-a-time integrity digest (`16 bytes/step`), applied to `LayerCacheStore` blobs and manifests (`go.syntax`, `ts.syntax`, `metrics`), plus zero-clone sorted dependency verification. Zero new crates added.

| Workload / Tier | Arm | Wall s (median [min..max]) | CPU s (median [min..max]) | Peak RSS MiB | `go.syntax` s | `ts.syntax` s | `metrics` s | Layer Disk MiB (blobs + manifests) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Full / **warm** | Base 0.5.10 | 6.55 [6.37..6.86] | 14.73 [14.35..15.34] | 908 | 0.78 | 0.48 | 0.40 | 338.3 + 5.33 |
| Full / **warm** | **L5 proto** | **5.63** [5.49..8.54] (**−14.0%**) | **13.76** [13.46..16.75] (**−6.6%**) | **869** (−39) | **0.35** (−55%) | **0.20** (−58%) | **0.20** (−50%) | **115.4 + 2.70** (**−65.9%**) |
| Full / **cold** | Base 0.5.10 | 11.71 [11.47..14.40] | 28.94 [28.55..34.96] | 991 | 3.58 | 1.26 | 1.64 | 338.3 + 5.33 |
| Full / **cold** | **L5 proto** | **10.56** [10.37..11.58] (**−9.8%**) | **27.98** [27.57..29.36] (**−3.3%**) | 1,066 | **3.05** (−15%) | **0.92** (−27%) | **1.38** (−16%) | **115.4 + 2.70** |
| Full / **edit** | Base 0.5.10 | 8.55 [8.37..10.92] | 17.81 [17.57..21.88] | 1,028 | 1.20 | 0.86 | 1.75 | — |
| Full / **edit** | **L5 proto** | **7.53** [7.28..11.24] (**−11.9%**) | **17.24** [16.80..21.48] (**−3.2%**) | 1,076 | **0.68** (−43%) | **0.52** (−40%) | **1.50** (−14%) | — |
| `core` / **warm** | Base 0.5.10 | 3.99 [3.88..7.77] | 9.30 [9.12..12.05] | 579 | 0.56 | 0.00 | 0.00 | 112.5 + 0.77 |
| `core` / **warm** | **L5 proto** | **3.66** [3.61..3.71] (**−8.3%**) | **8.87** [8.78..9.14] (**−4.6%**) | **564** (−15) | **0.24** (−57%) | 0.00 | 0.00 | **39.4 + 0.38** (**−65.0%**) |
| `core` / **cold** | Base 0.5.10 | 6.13 | 17.48 [16.58..23.02] | 497 | 2.63 | 0.00 | 0.00 | 112.5 + 0.77 |
| `core` / **cold** | **L5 proto** | **5.72** (**−6.7%**) | **16.87** [15.96..22.07] (**−3.5%**) | 497 | **2.16** (−18%) | 0.00 | 0.00 | **39.4 + 0.38** |
| `core` / **edit** | Base 0.5.10 | 4.25 | 10.15 [9.74..10.44] | 526 | 0.81 | 0.00 | 0.00 | — |
| `core` / **edit** | **L5 proto** | **4.05** (**−4.7%**) | **10.05** [9.19..10.65] (**−1.0%**) | 521 | **0.45** (−44%) | 0.00 | 0.00 | — |

*Every pair verified byte-identical via `cmp -s` across all 60 runs. `core` cold/edit were re-run after an initial load-198 host storm.*

### 3.3 L6 Measured Results (3 Interleaved Build Rounds + 5 Interleaved Runtime Rounds, Measured)

| Metric | Default (`LTO=on`) | `LTO=off` | Change |
|---|---:|---:|---:|
| Fresh build wall s (median [min..max]) | 216.13 [193.32..346.01] | 123.79 [107.45..137.49] | **−92.34 s (−42.7%)** |
| Fresh build CPU s (median [min..max]) | 520.91 [500.40..551.17] | 316.10 [306.44..355.43] | **−204.81 s (−39.3%)** |
| Build peak RSS / binary size | 3,635 MiB / 32.41 MiB | 3,672 MiB / 40.78 MiB | +37 MiB / +8.37 MiB |
| `core` warm CPU s / wall s | 9.40 [9.18..9.84] / 4.03 | 10.81 [10.35..11.35] / 4.60 | **+15.0% CPU / +14.1% wall (+0.57 s)** |
| `core` cold CPU s / wall s | 17.71 [16.37..19.26] / 6.15 | 19.37 [18.74..19.62] / 7.02 | **+9.4% CPU / +14.1% wall (+0.87 s)** |
| Full warm CPU s / wall s | 17.45 [14.88..18.56] / 7.96 | 18.62 [18.06..21.63] / 8.28 | **+6.7% CPU / +4.0% wall (+0.32 s)** |
| Full cold CPU s / wall s | 29.89 [28.70..31.53] / 12.12 | 35.53 [34.47..35.88] / 14.35 | **+18.9% CPU / +18.4% wall (+2.23 s)** |

### 3.4 Status of #130 "Next Targets" in 0.5.10

| #130 Item | Status in 0.5.10 | Evidence in 0.5.10 |
|---|---|---|
| 1. Fuse Go extractor's 4 whole-tree walks (`go/adapter.rs:770-920`) | **Still open** | `ts_node__child` is **5.20% of `core_cold` CPU** and **4.28% of `full_cold` CPU** (measured) — ~1.0 CPU-s on `core_cold` and ~1.3 CPU-s on `full_cold` (estimated) |
| 2. Index `GoTests::related_for_file` (`sdk/facts.rs:684`) | **Still open** | Still linear scan over `db.tests()`, but OAIZ's 3 rules declare `_tests: GoTests<'_>` unused; 0 ms on OAIZ today |
| 3. Rule summary rows `files_in_scope` (`analysis_plan.rs:291`) | **Still open** | Re-runs `file_matches_globs` for 34 × 20,280 = 689,520 pairs post-run; small share of the 0.58–0.72 s tail (most of tail is `apply_ignores`) |
| 4. Cold layer write (`layer_cache.rs`) | **Still open — solved by L5** | L5 cuts cold full wall by −1.15 s (−0.53 s Go, −0.34 s TS, −0.26 s metrics, measured) without extra threads |
| 5. Canonical Go projection cost | **Already bypassed for syntax checks (#131)** | Skipped when `syntax_level_rule_check` is true (`analysis_kernel/mod.rs:433`) |
| 6. Driver toolchain probes (`rustc -vV`, `cargo -V`) | **Still open** | Measured: `rustc -vV` 105 ms + `cargo -V` 35 ms; driver startup is 0.11–0.15 s per run (measured) |
| 7. Edit-loop tier measurement | **Closed here** | Measured across 5 rounds on both full repo and `core` (Section 2) |
| 8. `token.Pos` determinism gap (`emit.go:1490`) | **Fixed in 0.5.10** | `positionKey` now uses file-relative `Position.Offset` |
| 9. Orphaned layer blobs (`layer_cache.rs:600`) | **Still open** | `evict_stale_manifests_for_key` deletes only the manifest, leaking **+338 MiB/edit** on full repo (+113 MiB/edit on `core`, measured) |
| 10. Store-key checkout depth (`rules_store.rs:860`) | **Still open** | Still hashes one `cargo_config_{index:03}` `"absent"` line per ancestor to `/`, forcing a ~160–216 s compile when directory depth changes |
| 11. Cold-path metrics miss (`metrics.rs:48-100`) | **Still open — no external readers** | Confirmed via grep: zero callers outside `metrics.rs` read the metrics layer. Costs **1.80 s** on every `full_edit` and **1.74 s** on `full_cold` (measured) vs ~0.1 s direct derivation (estimated) |
| 12. Pre-source gap & report tail (`11-next-after-metrics-cliff.md`) | **Attributed here** | Pre-source gap (0.55–0.65 s) is `infer_go_module_roots` + `input_snapshot` calling `canonicalize`/`readlink` per file; report tail (0.58–0.72 s) is `apply_ignores` scanning 99.85% of files unnecessarily |

---

## 4. Ranked Levers for 0.5.10

*Effort is relative scope (`Small`, `Medium`, `Large`); no time estimates are given. All levers preserve "One Published Crate".*

| Rank | Lever | Gain (measured / estimated) | Cost | Risk | Files Touched | How to Prove Byte-Identical Output |
|---:|---|---|---|---|---|---|
| 1 | **`apply_ignores` pre-filter + `infer_go_module_roots` directory memo** | **Full (all tiers):** −0.8 to −1.0 s wall, −1.0 to −1.3 CPU-s **(estimated from 6.7% warm CPU share)**; **`core` (all tiers):** −0.3 to −0.4 s wall **(estimated from 5.2% warm CPU share)** | Small | Very low | `crates/polint/src/ignores.rs`, `crates/polint/src/go/lifecycle.rs` | `cmp -s` on `--format json` stdout across full & `core` (cold/warm/edit) + existing ignore & Go lifecycle unit tests |
| 2 | **L5: Zero-dep binary layer cache + 128-bit word hash + orphan blob cleanup** | **Full (measured):** warm −0.92 s (−14.0%), cold −1.15 s (−9.8%), edit −1.02 s (−11.9%), disk −65.9% (338 → 115 MiB), warm RSS −39 MiB. **`core` (measured):** warm −0.33 s (−8.3%), cold −0.41 s (−6.7%), edit −0.20 s (−4.7%). Stops +338 MiB/edit blob leak | Medium (cache schema bump; zero new crates) | Low | `crates/polint/src/analysis_kernel/incremental/{bin_codec.rs,layer_cache.rs,mod.rs}`, `go/adapter.rs`, `ts/adapter.rs` | `cmp -s` on `--format json` stdout across all 6 tiers (already verified across 60 prototype runs) + layer-cache corrupt/evict tests |
| 3 | **Skip metrics layer persistence on syntax-level rule checks** | **Full edit:** −1.4 to −1.6 s wall **(estimated from 1.80 s stage − ~0.1–0.2 s derive)**; **Full cold:** −1.4 to −1.5 s **(estimated from 1.74 s)**; **Full warm:** −0.2 to −0.3 s **(estimated)**; drops 99 MiB metrics blob | Small | Low (no external reader exists; verify deferred key ordering) | `crates/polint/src/metrics.rs`, `crates/polint/src/analysis_kernel/mod.rs` | `cmp -s` on `--format json` stdout + eager-vs-deferred metadata identity tests on metrics plans |
| 4 | **Fuse Go syntax extractor's 4 whole-tree walks into 1 visitor** | **`core` cold:** −0.7 to −1.0 CPU-s / −0.2 to −0.3 s wall **(estimated from 5.20% `ts_node__child`)**; **Full cold:** −0.9 to −1.2 CPU-s / −0.25 to −0.35 s wall **(estimated from 4.28%)** | Small | Very low (preserve exact fact emission order per family) | `crates/polint/src/go/adapter.rs` | `cmp -s` on `--format json` AND `go.syntax` native output digest equality before/after |
| 5 | **L1 (One-Crate variant): Feature-gated thin SDK in `polint` + prebuilt engine snapshot** | **Ice-cold:** fresh build ~160–216 s → ~35–50 s **(estimated)**; per-release adopt ~128 s → ~10–15 s **(estimated)**; compile RSS 3.66 GiB → <0.8 GiB **(estimated)**. Adds per-run snapshot cost (reuses L5 binary codec) | Large (build & snapshot protocol; stays inside `polint` crate via Cargo features) | High | `crates/polint/Cargo.toml`, `crates/polint/src/{lib.rs,cli/,runner/,core/db.rs}` | `cmp -s` on `--format json` across full & `core` + E1/E3 closure & snapshot gates |
| 6 | **Fix store-key checkout depth (`rules_store.rs`)** | Eliminates spurious ~160–216 s **(measured)** full rebuilds when worktrees sit at different directory depths | Small | Medium (must stay sound for real ancestor `.cargo/config.toml`) | `crates/polint/src/cache/rules_store.rs` | Fingerprint equality test for identical repos at depth 2 vs depth 6; miss test when an actual `.cargo/config.toml` exists |
| 7 | **Binary per-file cache entries + batching (`analysis/` 305 MiB)** | **Full cold:** reduces 3.94% CPU in `openat`/`renameat` (20,280 files, measured); **Full edit:** faster per-file restore on layer miss (~0.3–0.5 s estimated) | Medium | Low | `crates/polint/src/cache/mod.rs`, `go/adapter.rs`, `ts/adapter.rs` | `cmp -s` on `--format json` stdout + per-file cache corruption tests |
| 8 | **L6: Document `CARGO_PROFILE_RELEASE_LTO=off` for ephemeral CI** | **Measured:** −92.3 s wall (−42.7%) / −204.8 CPU-s (−39.3%) per fresh build; +4.0% to +18.9% runtime | None (docs only) | None (opt-in knob) | `docs/GITHUB-ACTION.md`, `README.md` | `cmp -s` already verified across 40 interleaved runs |

---

## 5. Top 3 Next Tasks (One PR Each)

1. **PR 1 — Pre-filter `apply_ignores` and memoize `infer_go_module_roots` directories**
   - In `crates/polint/src/ignores.rs::collect_file_directives`, return early when `!file.source.contains(DIRECTIVE_PREFIX)`.
   - In `crates/polint/src/go/lifecycle.rs::infer_go_module_roots`, cache `parent_dir -> Option<String>` in a local `HashMap` (walking up and recording every visited directory once) instead of calling `repo_file_exists` (`canonicalize`/`readlink`) for every Go file.
   - Expected return: **~0.8–1.0 s off every full-repo run** (cold, warm, edit) and **~0.3–0.4 s off every `core` run** (estimated from measured 6.7% / 5.2% warm CPU shares), zero cache-format change, trivial `cmp -s` proof.

2. **PR 2 — L5: Zero-dependency binary layer cache + 128-bit word-at-a-time hash + orphan blob eviction**
   - Land the `bin_codec.rs` serde binary format (`PLB1`) and 128-bit word-at-a-time `payload_digest_for_bytes` inside `crates/polint/src/analysis_kernel/incremental/`, bump the layer manifest schema, replace the clone-and-sort manifest check with a zero-allocation sorted check, and delete the evicted manifest's unreferenced blob in `evict_stale_manifests_for_key`.
   - Measured return on OAIZ: **−0.92 s (−14.0%) full warm, −1.15 s (−9.8%) full cold, −1.02 s (−11.9%) full edit, −0.33 s (−8.3%) `core` warm, −65.9% layer disk (338.3 → 115.4 MiB)**, zero new crates, byte-identical output verified via `cmp -s`.

3. **PR 3 — Derive metrics directly on syntax-level checks (skip metrics layer persistence)**
   - In `crates/polint/src/metrics.rs` and `analysis_kernel/mod.rs`, when `syntax_level_rule_check` is true, derive metric facts directly from the restored syntax facts without building `CanonicalMetricsContext`, computing a metrics layer key, or reading/writing the 99 MiB metrics layer blob (preserving deferred metadata ordering).
   - Expected return on OAIZ: **−1.4 to −1.6 s on every `full_edit` and `full_cold` run** (estimated from measured 1.80 s / 1.74 s metrics stage), eliminates 99 MiB disk writes per edit, verified via `cmp -s` and eager-vs-deferred metadata tests.
