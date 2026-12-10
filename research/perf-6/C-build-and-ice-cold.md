# Research C: Rule-Host Build Time and the Ice-Cold Path

Date: 2026-12-09
Base revision: `polint` `0.5.10` (`df3d33b7`, right after `#167` at `946c1dbf`)
OAIZ revision: `oaiz-io/oaiz` `origin/main` (`5df83d59c8`, `.polint/rules` pointed at local `polint` `0.5.10`)
Constraint: **One Published Crate** (users depend only on `polint`; `polint-macros` is the one exception).

## TL;DR

1. **Measured:** The `polint` crate alone takes **74–76%** of an ice-cold `-j 4` rule-host build (**97.2 s** of **131.7 s** on OAIZ; **94.2 s** of **125.6 s** on `examples/multiple-rules`) and **3.65 GB** peak RSS; `polint` caps scaling at `-j 16` (**70.5 s** vs **69.9 s** at `-j 25`).
2. **Measured:** Sharing one machine-global `rules-target` directory cuts a fresh-worktree rule edit from **131.7 s** to **4.18 s** (**31.5×** wall, **33.2×** CPU) with zero runtime loss and zero ABI risk.
3. **Measured:** **L1 (thin SDK)** works inside **One Published Crate** via a Cargo feature (`default-features = false` / `sdk`) and cuts ice-cold builds to **39.5 s** on examples (**3.2×**) and **49.2 s** on OAIZ as-is (**2.7×**, or **40.9 s** without OAIZ's direct `oxc_*` deps), with **−54%** peak RSS.
4. **Measured:** **18.96%** of `polint`'s **4.90M** LLVM IR lines come from **540** `core::slice::sort` monomorphizations, **12.74%** from `serde`, and **7.2%** from `cli`/`clap` compiled into every rule host unused.
5. **Measured:** **L6 (`lto=off`)** cuts build CPU **−21.3%** but slows OAIZ warm checks **+6.7%** (`core`) and **+29.5%** (`frontend`); **L7 (crate split)** is impossible under One Published Crate and its module DAG only overlaps `go` behind `ts`.

---

## Method

- **Host:** Linux 6.8 (`hermes-ax102`), 32 CPUs, heavy foreign load (**46–78** during runs). Because wall time is noisy under load, every run reports both **wall seconds** and **`/usr/bin/time -v` CPU seconds (`user + sys`)** plus exact peak RSS (`ru_maxrss`). `perf stat` is blocked by `kernel.perf_event_paranoid = 4`.
- **Toolchains:** `examples/multiple-rules` uses `rustc 1.95.0` (from `polint`'s `rust-toolchain.toml`). `oaiz-polint-rules` uses `rustc 1.100.1` (from OAIZ's `rust-toolchain.toml` and `rust-version = "1.100.1"`). Both toolchains link with bundled `rust-lld` (`-fuse-ld=lld`).
- **Workloads:**
  1. **Example pack:** standalone copy of `examples/multiple-rules/.polint/rules` (Go + TS rules, depends only on `polint`).
  2. **OAIZ pack:** detached scratch worktree of `oaiz-io/oaiz` `origin/main` (`5df83d59c8`), 42 rule files (**13,655** lines), `polint` path pointed at `crates/polint` (`0.5.10`). OAIZ also depends directly on `regex` and `oxc_{allocator,ast,ast_visit,parser,span}` (for `src/frontend_syntax.rs`).
- **Sampling:** Interleaved A/B rounds with rotating arm order (`n = 3` for ice-cold builds, `n = 2` for `-j 16`/`-j 25`/features/`-Z threads`, `n = 3` cold and `n = 5` warm for OAIZ runtime checks, `n = 5` for rule-edit rebuilds). Every number reports **median [min–max]** and is tagged **(measured)** or **(estimated)**.
- **Byte-identity gate:** Every build-profile variant ran `oaiz-polint-rules check --profile frontend --format json` and `--profile core --format json` and compared stdout with `cmp -s` against default release. All 8 comparisons were byte-identical (`sha256` `5129e2c8a426` on `frontend`, `566ad87c909f` on `core`).

---

## Measured Profile (Questions 1 & 4)

### 1. Ice-cold build baseline and job-slot scaling (measured)

`polint` `0.5.10` contains **201,086** non-test Rust lines (**313,549** total lines) and builds a **115 MB** (Rust 1.95) to **132 MB** (Rust 1.100.1) `.rlib` out of **332 MB** total `.rlib`s.

| Workload & jobs (`-j`) | Units | Wall s (med [min–max]) | CPU s (med [min–max]) | Effective cores (`CPU/Wall`) | Avg active Cargo units | Peak RSS MB (med [min–max]) | Binary MB | Target MB | `polint` crate s (`fe` + `cg`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `example-multi` `-j 4` (1.95) | 261 | 125.64 [125.17–378.06] | 411.24 [410.04–623.36] | 3.27 / 4 | 1.78 / 4 | 3,635 [3,552–3,656] | 28.37 | 691.2 | 94.18 (27.38 + 66.80) |
| `oaiz` `-j 4` (1.100.1) | 251 | 131.74 [129.25–155.23] | 419.06 [413.95–473.85] | 3.18 / 4 | 1.76 / 4 | 3,648 [3,642–3,650] | 32.41 | 658.4 | 97.23 (31.37 + 65.86) |
| `oaiz` `-j 16` (1.100.1) | 251 | 70.45 [70.22–70.68] | 463.10 [462.35–463.85] | 6.57 / 16 | 2.55 / 16 | 4,688 [4,678–4,698] | 32.41 | 658.3 | 56.12 (27.62 + 28.50) |
| `oaiz` `-j 25` (polint 80% default on 32c) | 251 | 69.85 [69.75–69.95] | 472.45 [471.98–472.92] | 6.76 / 25 | 2.49 / 25 | 4,720 [4,719–4,722] | 32.41 | 658.3 | 56.37 (27.59 + 28.78) |

**How many job slots rustc uses (measured):**
- Dependencies (`0 → 35 s` at `-j 4`, `0 → 10 s` at `-j 16`/`-j 25`) saturate available job slots.
- Once dependencies finish, `polint` runs alone (`avg_active = 1.06–1.08` Cargo units).
- `polint` frontend (**27.4–31.4 s**) uses **1 core** regardless of `-j` (**4%** of 25 slots).
- `polint` codegen uses up to **16** LLVM threads (default `codegen-units = 16`), so moving from `-j 16` to `-j 25` saves **0.60 s** (**0.8%**) while holding peak RSS at **4.72 GB** (**+1.07 GB** over `-j 4`).

### 2. Where `polint` and rule-binary compile time goes (`-Z time-passes`, `-j 4`, measured)

Single profiled runs with `RUSTC_BOOTSTRAP=1 cargo rustc --release -- -Z time-passes` (Rust 1.100.1, `-j 4`):

| Stage (`polint` lib, total **140.19 s** under load) | Time s | Share of `polint` | RSS transition | Parallelism |
|---|---:|---:|---:|---|
| Frontend: `expand_crate` + `resolve_crate` | 2.96 | 2.1% | 42 → 652 MB | 1 thread |
| Frontend: `coherence_checking` + `misc_checking` + `lint` | 3.70 | 2.6% | 807 → 981 MB | 1 thread |
| Frontend: `type_check_crate` | 10.45 | 7.5% | 818 → 1,261 MB | 1 thread |
| Frontend: `MIR_borrow_checking` | 11.14 | 7.9% | 1,261 → 1,917 MB | 1 thread |
| Frontend: `generate_crate_metadata` | 16.28 | 11.6% | 1,923 → 2,952 MB | 1 thread (+1,029 MB) |
| Codegen: `codegen_crate` (`monomorphization` 8.00 s, `partition` 1.18 s, `codegen_to_LLVM_IR` 8.37 s) | 33.52 | 23.9% | 2,953 → 3,576 MB | 1 thread + CGU workers |
| Codegen: `LLVM_passes` (overlaps `codegen_crate` / `finish_ongoing_codegen`) | 38.00 | 27.1% | 3,218 → 1,311 MB | Up to min(`-j`, 16) |
| Codegen: `LLVM_thinlto` (inside `finish_ongoing_codegen` 60.82 s) | 55.97 | 39.9% | 1,311 → 1,231 MB | Up to min(`-j`, 16) |
| Archive: `link_rlib` | 0.38 | 0.3% | 295 → 357 MB | 1 thread |

Rule binary `oaiz-polint-rules` (`-Z time-passes`, total **4.86 s**): frontend **0.51 s** (10.5%), `codegen_crate` **2.01 s** (41.4%), `LLVM_thinlto` **1.92 s** (39.5%), `run_linker` (`rust-lld`) **0.22 s** (4.6%). Linking is not a bottleneck because bundled `rust-lld` links the 33 MB binary in **0.22 s**.

### 3. Dependency weight (measured from `--timings`, `-j 4`)

All 247–257 dependency units finish in **35.5 s** (OAIZ) / **36.0 s** (`example-multi`) before `polint` starts. Top crates by single-unit wall duration on OAIZ:

| Crate | Wall s (OAIZ) | Frontend s | Codegen s | `.rlib` MB (`1.95`) | Pulled in by |
|---|---:|---:|---:|---:|---|
| `oxc_parser` | 14.50 | 2.27 | 12.23 | 6.9 | `lang-typescript` (and OAIZ directly) |
| `regex-automata` | 8.69 | 1.79 | 6.90 | 7.2 | `globset`, `ignore`, `tracing-subscriber`, OAIZ `regex` |
| `clap_builder` | 6.49 | 1.11 | 5.38 | 3.7 | `polint` (`cli` + `runner`) |
| `oxc_ast` | 6.16 | 2.58 | 3.58 | 11.0 | `lang-typescript` (and OAIZ directly) |
| `oxc_semantic` | 5.07 | 0.92 | 4.15 | 2.9 | `lang-typescript` |
| `tracing-subscriber` | 4.67 | 1.15 | 3.52 | 1.9 | `polint` (`cli` logging) |
| `syn` | 4.12 | 2.88 | 1.24 | 12.0 + 11.0 | `serde_derive`, `clap_derive`, `polint-macros`, `thiserror` |
| `regex-syntax` | 4.06 | 1.01 | 3.05 | 7.0 | `regex-automata` |
| `oxc_resolver` | 3.91 | 1.09 | 2.82 | 1.4 | `lang-typescript` (also pulls `url`→`idna`→`icu_*`, `simd-json`) |
| `ignore` | 3.69 | 0.56 | 3.13 | 1.6 | `polint::fs` |
| `toml` | 3.55 | 0.76 | 2.79 | 2.4 | `polint::config`, `RuleConfigValue` |
| `tree-sitter` (C build) | 3.42 | — | — | 1.1 | `lang-go` |
| `aho-corasick` | 3.35 | 0.72 | 2.63 | 2.6 | `globset`, `regex` |
| `icu_locale_core` / `icu_segmenter` | 3.49 | 0.62 | 2.87 | 9.3 + 7.0 (`1.95`) | `oxc_resolver` (`url`), `oxc-miette` (`textwrap`) |

`lang-typescript` adds **114** normal crates (**103 → 217**); `lang-go` adds only **4** crates (**103 → 107**).

### 4. Generic monomorphization hot spots (`--emit=llvm-ir`, measured)

Emitting LLVM IR for `polint` (`--release -- --emit=llvm-ir -C lto=off`) produced **560 MB** and **4,897,224** function IR lines across **12,591** defined functions (equivalent to `cargo llvm-lines`):

| Category / symbol group | LLVM IR lines | Share | Functions | Root cause |
|---|---:|---:|---:|---|
| `core::slice::sort::*` (`quicksort` 491k, `drift::sort` 260k, `driftsort_main` 36k, `smallsort` 63k, `pivot` 26k) | 928,320 | **18.96%** | 2,372 | **540** `quicksort` instantiations across **421** element types (`496` `.sort`/`.sort_by`/`.sort_by_key` sites; unique closures multiply copies) |
| `serde` (`deserialize` 330k, `serialize_field`, `visit_map`, etc.) | 624,014 | **12.74%** | 2,186 | `#[derive(Serialize, Deserialize)]` on internal analysis structs (`analysis_neutral` 189k, `analysis_api` 72k, `go` 62k) |
| `core::ptr::drop_glue` | 204,683 | 4.18% | 2,101 | Large struct/enum count across `analysis_neutral` + frontends |
| `rayon` (`join_context`, `bridge_producer_consumer`, `execute`) | 170,783 | 3.49% | 796 | 100+ parallel iterator sites |
| `clap` / `clap_derive` (`augment_args*`) | 138,178 | 2.82% | 456 | Full CLI parser compiled into `libpolint` even for rule hosts |
| `HashMap` / `BTreeMap` | 132,196 | 2.70% | 374 | Map instantiations across fact stores |

By `polint` module: `analysis_neutral` accounts for **1,613,646** IR lines (**32.95%**), `ts` **631,731** (**12.90%**), `analysis_kernel` **322,338** (**6.58%**), `go` **299,485** (**6.12%**), `cli` **215,118** (**4.39%** — never called by a rule host). All SDK-side modules combined (`sdk`, `core`, `runner`, `diagnostics`, `policy_queries`, `rule_manifest`, `internal_core`) are **20,544** non-test lines (**10.2%** of `polint`).

### 5. Rebuild after a rule edit (Question 4, measured)

Five interleaved rounds per arm after a semantic edit in a single rule file (`frontend_colors.rs` in OAIZ; `no_raw_colors.rs` in `example-multi`), `-j 4`:

| Arm | Compiled units | Wall s (med [min–max]) | CPU s (med [min–max]) | Peak RSS MB | OAIZ warm `frontend` s | OAIZ warm `core` s |
|---|---:|---:|---:|---:|---:|---:|
| `example-multi` default release | 1 | 0.47 [0.46–0.49] | 0.90 [0.90–0.94] | 232 | — | — |
| `example-multi` + `incremental=true` | 1 | 0.47 [0.46–0.48] | 0.90 [0.89–0.98] | 232 | — | — |
| `example-multi` rule `opt-level=0` + `incr` | 1 | 0.35 [0.34–0.38] | 0.60 [0.52–0.62] | 226 | — | — |
| `oaiz` default release | 1 | 4.20 [4.17–4.24] | 12.61 [12.49–12.66] | 446 | 1.21 [1.18–1.25] | 3.82 [3.76–3.85] |
| `oaiz` + `incremental=true` (item or body edit) | 1 | 4.23 [4.20–4.29] | 12.66 [12.58–12.98] | 444 | 1.21 (same) | 3.82 (same) |
| `oaiz` rule `opt-level=0` + `incr` (`polint` stays `opt-3`) | 1 | 1.32 [1.29–1.39] | 2.21 [2.14–2.30] | 394 | 1.56 (+28.9%) | **8.63 (+125.9%)** |
| **Fresh 2nd OAIZ worktree + shared target dir** | **1** | **4.18** | **12.64** | **444** | 1.21 | 3.82 |

**Why rule edits stay fast — and what breaks them:**
- With a warm target directory, Cargo already recompiles **only the rule crate** (**0.47 s** on examples, **4.20 s** on OAIZ).
- `CARGO_PROFILE_RELEASE_INCREMENTAL=true` gives **0.00 s** gain even on body-only edits (**4.23 s** vs **4.23 s**) under release ThinLTO.
- Setting `opt-level=0` on only the rule crate cuts OAIZ rebuilds by **2.88 s** (**4.20 → 1.32 s**), but slows OAIZ `core` warm checks by **+4.81 s** (**3.82 → 8.63 s**) because OAIZ's rules scan Go source in Rust — it loses on the **first** check.
- **What actually causes slow rebuilds after a rule edit:**
  1. **New git worktree:** `rules_store` shares only the final binary on exact source hits. A 1-line rule edit misses the store and builds into an empty per-checkout `.polint/cache/rules-target` (**131.7 s** instead of **4.18 s**).
  2. **Toolchain mismatch:** Running from a directory with a different `rust-toolchain.toml` or `POLINT_RULES_TOOLCHAIN` invalidates the target dir.
  3. **Profile or `RUSTFLAGS` change:** Switching `POLINT_RULES_PROFILE` (`release` ↔ `dev`) or Cargo config rebuilds all dependencies.
  4. **Rule `Cargo.toml` feature edits:** Changing `polint` features recompiles `polint` (**94–97 s**).

---

## Re-Measurement of PR #130 Levers on 0.5.10 (Question 2)

### L1 — Prebuilt engine + thin SDK (under One Published Crate)

**Can L1 obey One Published Crate?** **Yes.** Gate the engine modules (`analysis`, `analysis_kernel`, `analysis_neutral`, `go`, `ts`, `cli`, `cache`, `fs`, `git`, `rule_test`, `baseline`) behind an `engine` feature enabled by default (`default = ["engine", "lang-go", "lang-typescript"]`, with `[[bin]] name = "polint"` setting `required-features = ["engine"]`). Rule packs depend on the **same single `polint` crate** with `default-features = false` (or `features = ["sdk"]`). No second published crate is needed.

**Measured throwaway prototype (`-j 4`, 3 interleaved rounds):** Built `polint-thin-sdk` (**17,834** lines of real serde/view/sort/globset/rayon code, matching `polint`'s **20,544**-line SDK surface and exact SDK dependency closure: `serde`, `serde_json`, `toml`, `globset`, `anyhow`, `thiserror`, `rayon`, `tracing`, `foldhash`, `polint-macros`) plus three packs:

| Pack (`-j 4`, release) | Units | Wall s (med [min–max]) | CPU s (med [min–max]) | Peak RSS MB | Binary MB | Target MB | vs `0.5.10` baseline |
|---|---:|---:|---:|---:|---:|---:|---|
| `l1-example` | 66 | 39.47 [39.21–39.52] | 110.75 [110.23–111.04] | 1,661 | 2.79 | 205.2 | **−68.6% wall, −73.1% CPU, −54.3% RSS** |
| `l1-oaiz-no-oxc` (+ `regex`, ~9k rule lines) | 67 | 40.91 [40.76–40.93] | 114.23 [113.99–114.36] | 1,665 | 3.99 | 218.0 | **−68.9% wall, −72.7% CPU, −54.4% RSS** |
| `l1-oaiz-as-is` (+ `regex` + OAIZ's `oxc_*`) | 151 | 49.24 [48.84–49.27] | 157.94 [157.58–158.38] | 1,662 | 5.10 | 380.8 | **−62.6% wall, −62.3% CPU, −54.4% RSS** |

Note: OAIZ's `src/frontend_syntax.rs` imports `oxc_parser` directly (to walk JSX inside callbacks omitted by `polint 0.5`). Even with OAIZ keeping `oxc_*`, L1 cuts OAIZ ice-cold builds by **2.7×**; migrating `frontend_syntax.rs` to `polint` facts reaches **3.2×**. Note also that L1 requires a versioned fact-snapshot protocol between the prebuilt `polint` binary and the rule process (PR #130's E3 snapshot-tax gate still applies).

### L6 — ThinLTO off (`CARGO_PROFILE_RELEASE_LTO=off`) and profile variants

**Measured (`-j 4`, 3 interleaved build rounds; 3 cold / 5 warm interleaved OAIZ runtime rounds; all outputs byte-identical via `cmp`):**

| Profile arm (`-j 4`) | Build Wall s | Build CPU s (Δ) | Peak RSS MB | Bin MB | OAIZ `frontend` warm s (Δ) | OAIZ `core` warm s (Δ) | Break-even warm runs (`frontend` / `core`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `oaiz` default (`opt=3`, thin-local LTO, `cgu=16`) | 131.74 [129.25–155.23] | 419.06 [413.95–473.85] | 3,648 | 32.41 | 1.40 [1.26–1.54] | 4.11 [3.95–7.20] | — |
| **L6: `lto=off`** | 115.35 [101.45–156.35] | **329.72 (−21.3%)** | 3,670 | 40.79 | 1.82 **(+29.5% wall, +64.4% CPU)** | 4.38 **(+6.7% wall, +5.1% CPU)** | **~39 / ~61** |
| `cgu=64` + `lto=off` | 111.55 [102.87–183.82] | **321.90 (−23.2%)** | 3,564 | 42.43 | 1.90 (+35.1%) | 4.53 (+10.4%) | ~40 / ~48 |
| `opt=2` + `lto=off` | 155.28 [104.76–319.79] | 361.49 (−13.7%) | 3,660 | 40.31 | 2.11 (+50.4%) | 4.53 (+10.4%) | Dominated by `lto=off` |
| `POLINT_RULES_PROFILE=dev` (existing defaults) | 50.84 [48.26–87.94] | **115.04 (−72.6%)** | 3,255 | 131.65 | 14.51 **(+933.5%)** | 26.74 **(+551.2%)** | **~6 / ~4** |
| `example-multi` default | 125.64 [125.17–378.06] | 411.24 [410.04–623.36] | 3,635 | 28.37 | — | — | — |
| `example-multi` **L6: `lto=off`** | 101.90 [96.44–107.51] | **308.05 (−25.1%)** | 3,621 | 33.48 | — | — | — |
| `example-multi` `dev` | 47.28 [46.45–64.70] | **109.54 (−73.4%)** | 3,294 | 106.60 | — | — | — |

**Verdict on L6:** Confirms PR #130's build CPU win (**−21.3%** OAIZ, **−25.1%** examples) and reveals a sharper runtime penalty on `frontend` (**+29.5% wall / +64.4% CPU**) than on `core` (**+6.7%**). Keep L6 strictly as an opt-in CI knob for low-run-count jobs, never as the default profile.

### L7 — Parallel crate split (and single-crate `-Z threads` reference)

**Is an internal crate split behind One Published Crate possible?** **No.**
1. Cargo allows only **one `[lib]` target** per package.
2. Cargo rejects publishing any crate with path-only `[dependencies]`; every internal library crate that `polint` depends on must be published on crates.io, which violates **One Published Crate**.

**What would L7 gain even if allowed? (estimated from 0.5.10's actual module import graph):**
Inspecting `use crate::` across `crates/polint/src/` shows that **both** `ts` (44.4k lines) and `go` (17.1k lines) depend on `analysis_neutral` (67.3k lines, 33.5% of the crate). A 4-crate split produces a mostly serial DAG:
`base (5.6k, ~1 s fe)` → `analysis_neutral (67.3k, ~10 s fe)` → `ts (44.4k, ~7 s fe) || go (17.1k, ~3 s fe)` → `facade (45k, ~7 s fe)`.
Only `go`'s **~3–4 s** frontend (estimated) overlaps with `ts` — roughly **2–3%** of ice-cold makespan, before subtracting cross-crate `.rmeta` serialization overhead.

**Single-crate parallel frontend reference (`-Z threads=N`, nightly/bootstrap only, measured on `polint` crate alone, deps prebuilt, `n = 2`):**

| Arm (`polint` crate only) | Wall s (med [min–max]) | CPU s (med [min–max]) | Peak RSS MB | `polint` frontend s | `polint` codegen s |
|---|---:|---:|---:|---:|---:|
| `-j 4`, 1 thread (stable) | 98.77 [98.67–98.86] | 305.07 [304.25–305.90] | 3,680 | 27.53 [27.33–27.74] | 60.16 |
| `-j 4`, `-Z threads=4` | 89.25 [88.98–89.53] | 312.65 [311.59–313.71] | 3,915 (+235) | **17.95 (−34.8%)** | 60.41 |
| `-j 8`, 1 thread (stable) | 70.75 [70.49–71.00] | 320.67 [319.28–322.06] | 4,168 | 27.36 [27.22–27.50] | 35.07 |
| `-j 8`, `-Z threads=8` | 57.43 [56.38–58.48] | 334.36 [334.22–334.49] | 4,679 (+511) | **14.19 (−48.1%)** | 34.84 |

When rustc stabilizes `-Z threads`, `polint` will get a **35–48%** frontend speedup inside one crate with zero architectural change.

---

## Other Build Levers (Question 3)

### Feature trimming today (measured, `-j 4`, `n = 2`, Rust 1.95)

| Feature set | Units | Wall s | CPU s (Δ vs default) | Peak RSS MB | Target MB | `polint` s (`fe` + `cg`) |
|---|---:|---:|---:|---:|---:|---:|
| Default (`lang-go` + `lang-typescript`) | 261 | 125.64 | 411.24 | 3,635 | 691.2 | 94.18 (27.38 + 66.80) |
| `lang-typescript` only | 240 | 120.75 [120.26–121.24] | 395.67 (−3.8%) | 3,580 | 592.1 | 92.12 (26.65 + 65.47) |
| `lang-go` only | 152 | 103.12 [103.04–103.20] | **325.57 (−20.8%)** | 3,340 | 420.0 | 85.66 (24.98 + 60.69) |
| `--no-default-features` | 130 | 98.19 [98.19–98.19] | **307.00 (−25.3%)** | 3,281 | 372.2 | 82.87 (24.17 + 58.69) |

**Two concrete leaks found in `crates/polint/src/`:**
1. `ts/mod.rs` and `go/mod.rs` leave most submodules ungated when their language feature is off (`ts/{binding,constraints,inventory,module_graph,object_model,points_to,scope,semantic_graph_build,types}`, `go/{flow,module_graph,rta,semantic,symbol_graph,typed_calls}`), and `analysis_neutral` (67.3k lines) always compiles. That is why `--no-default-features` still takes **82.9 s** for `polint`.
2. `cli` (**5,689** lines + `clap_derive` **138k** IR lines + `rule_test` + `baseline` + `git`) compiles unconditionally into `libpolint` even though rule hosts call only `polint::runner::run_cli` (which has its own tiny CLI parser and never calls `crate::cli`). Moving `cli` behind a default-on `cli` feature (and replacing `clap` in `runner/mod.rs` with a ~120-line manual arg parser) removes `clap_builder` (**6.5 s**), `clap_derive`, `tracing-subscriber` (**4.7 s**), and **~7.2%** of `polint`'s LLVM IR from packs that opt into `default-features = false, features = ["lang-go", "lang-typescript"]` (**estimated ~12–18 s** saved on `-j 4` ice-cold builds).

### Shared target dirs, `sccache`, and cached prebuilt `polint` rlib

- **Machine-global shared `rules-target` dir (measured: 131.7 s → 4.18 s on a 2nd worktree rule edit):** `CacheLayout::rules_target_dir()` defaults to per-checkout `.polint/cache/rules-target`, even though `POLINT_RULES_TARGET_DIR`, `TargetLock`, and LRU eviction (`rules_budget.rs`) already exist. Defaulting local runs to `~/.cache/polint/rules-target` (under the same `0700` cache root as `store/`, while `action.yml` keeps `.polint/cache/rules-target` via `POLINT_RULES_TARGET_DIR`) eliminates every cross-worktree and cross-repo recompile of `polint` and its 250 dependencies with **zero ABI risk** because Cargo manages its own fingerprints.
- **`sccache` (estimated):** Caches `rustc` `.rlib` artifacts across ephemeral CI runners keyed on compiler hash + flags + dep hashes. For a rule-host build, `polint` + deps account for **~96%** of build CPU, so a warm `sccache` hit reduces CI ice-cold builds toward link + build-scripts + rule crate (**~10–15 s**, estimated). However, `action.yml` already caches `.polint/cache/rules-target` per `(OS, arch, env-digest, deps-digest)`, which avoids `sccache` daemon setup and also caches build scripts. `sccache` only adds value for teams running self-hosted / non-GitHub CI without `action.yml`.
- **Prebuilt distributed `polint` `.rlib` per version (measured artifact size, estimated benefit):** `libpolint-*.rlib` is **115–132 MB** (all dep `.rlib`s total **332 MB**; zstd-compressed ~100–130 MB, estimated). **Hard blocker:** Rust has no stable `.rlib` ABI — an `.rlib` is tied to the exact `rustc -vV` commit hash, target triple, feature set, profile, and Cargo `-C metadata` hash. Distributing prebuilt `.rlib`s breaks on every Rust minor release and whenever a rule pack's `Cargo.lock` resolves a different transitive version of `serde`/`syn`/`oxc_*`. Local shared `rules-target` + `action.yml` target cache give the same **~96%** skip on hit without ABI fragility.

---

## Ranked Levers

| Rank | Lever | Gain (measured unless noted) | Cost | Risk | Files touched | Proof of byte-identical output |
|---:|---|---|---|---|---|---|
| 1 | **Machine-global shared `rules-target` dir** (local default, CI keeps repo-local via `action.yml`) | Fresh-worktree rule edit: **131.7 → 4.18 s** (**31.5×** wall, **33.2×** CPU, **−88%** RSS) **(measured)** | Small | Low: Cargo locks + `TargetLock` + existing LRU eviction; must preserve `action.yml` contract | `crates/polint/src/cache/mod.rs`, `crates/polint/src/cache/rules_budget.rs`, `action.yml`, `crates/polint/tests/github_action_cache.rs` | `cmp` JSON stdout on OAIZ `core` + `frontend`; verify 2nd worktree compiles 1 crate |
| 2 | **L1: Thin SDK via Cargo feature inside `polint`** (`default-features = false` + prebuilt-engine snapshot) | Ice-cold `-j 4`: **125.6 → 39.5 s** (examples, **3.2×**), **131.7 → 49.2 s** (OAIZ as-is, **2.7×**), **40.9 s** (OAIZ no-oxc, **3.2×**); **−54%** RSS, **−84% to −90%** bin **(measured prototype)** | Large (snapshot wire format + `core/db.rs` split) | Medium: must keep snapshot round-trip tax small (E3) and keep SDK signatures unchanged | `crates/polint/Cargo.toml`, `crates/polint/src/{lib,runner,cli,core/db,sdk}/*` | Run `cmp` on `polint check --format json` (and all example/eval fixtures) between embedded and snapshot execution |
| 3 | **De-monomorphize `slice::sort` hot spots** (type-erased / `Ord` / `fn` comparator helpers for the 540 `quicksort` copies) | Removes up to **~15–18%** of `polint`'s 4.90M LLVM IR lines (**estimated ~10–18 s** off `polint` codegen/LTO at `-j 4`, **estimated −200–400 MB** RSS) | Medium (mechanical across `analysis_neutral`, `ir`, `ts`) | Low: must preserve exact tie-breaking order (`stable` vs `unstable`) | `crates/polint/src/{analysis_neutral,internal_core,ir,analysis_api,ts}/*` | `cmp` fact dumps (`make js-bench`) + OAIZ `core`/`frontend` JSON stdout before/after |
| 4 | **Tighten feature gating (`lang-go`, `lang-typescript`, new default-on `cli` feature)** | Go-only packs already save **−20.8% CPU** (**measured**); gating ungated `ts/`+`go/` submodules and `cli`/`clap` saves **estimated ~12–25 s** more on single-language / rule-host builds | Small–Medium | Low: keep `default = ["cli", "lang-go", "lang-typescript"]` so zero public API breaks | `crates/polint/Cargo.toml`, `crates/polint/src/{lib,ts/mod,go/mod,runner/mod}.rs` | `cargo test --no-default-features`, `--features lang-go`, `--features lang-typescript`; `cmp` JSON stdout on OAIZ & examples |
| 5 | **L6: Opt-in `lto=off` for ephemeral CI builds** (`POLINT_RULES_LTO=off` / `action.yml` input) | Ice-cold CPU **−21.3%** (OAIZ) / **−25.1%** (examples) **(measured)** | Trivial | Runtime trade-off: **+6.7%** OAIZ `core`, **+29.5%** `frontend`; loses past ~39–61 runs **(measured)** | `crates/polint/src/cli/mod.rs`, `crates/polint/src/cache/rules_store.rs`, `action.yml` | Verified **byte-identical** via `cmp` on OAIZ `core` & `frontend` |
| 6 | **Document `POLINT_RULES_PROFILE=dev` for 1–3 one-shot checks** | Ice-cold CPU **−72.6%**, wall **−61.4%** **(measured)** | Zero (already shipped) | Runtime **6–10×** slower; binary **4.1×** larger; loses past 4–6 checks **(measured)** | Docs only | Verified **byte-identical** via `cmp` on OAIZ `core` & `frontend` |
| — | **Rejected: L7 (multi-crate split)** | **~2–3%** makespan ceiling even if allowed **(estimated)** | High | **Blocked by One Published Crate** (Cargo forbids unpublished path deps in published crates) | — | — |
| — | **Rejected: Prebuilt distributed `polint` `.rlib`** | ~96% on exact hit **(estimated)** | High (per-rustc release matrix) | Fragile: no stable Rust `.rlib` ABI across compiler or transitive-dep changes | — | — |
| — | **Rejected: Rule-crate `opt-level=0` or `release.incremental=true`** | `incr`: **0.00 s**; rule `opt-0`: **−2.88 s** rebuild **(measured)** | Small | Rule `opt-0` adds **+4.81 s** on OAIZ `core` warm check (net loss on run #1) **(measured)** | — | Verified **byte-identical** via `cmp` |

---

## Top 3 Next Tasks (One PR Each)

1. **PR 1 — Default local rule-host builds to a shared machine-global `rules-target` directory.**
   - Change `CacheLayout::rules_target_dir()` to default to `<user-cache>/polint/rules-target` (under the existing `0700` store root, with existing `TargetLock` and `POLINT_RULES_TARGET_MAX_MB` LRU eviction) whenever `POLINT_RULES_TARGET_DIR` is unset and `GITHUB_ACTIONS` is not set (or pass `POLINT_RULES_TARGET_DIR=.polint/cache/rules-target` in `action.yml`).
   - **Impact (measured):** Turns fresh-worktree rule-edit rebuilds from **131.7 s** to **4.18 s** (**31.5×** wall, **33.2×** CPU) with zero runtime impact and byte-identical output.
2. **PR 2 — Gate `cli` (and ungated `ts/` / `go/` submodules) behind Cargo features inside the single `polint` crate.**
   - Add default-on `cli` feature (`required-features = ["cli"]` on `[[bin]] name = "polint"`), replace `clap` in `runner/mod.rs` with a small manual argument parser, and finish `#[cfg(feature = "lang-*")]` gating on the leaked `ts/` and `go/` submodules.
   - **Impact:** Removes `clap` + `cli` (**~7.2%** of `polint` LLVM IR + **6.5 s** `clap_builder`) from rule-host builds that opt out of `cli`, and lets Go-only / TS-only packs skip the unused frontend completely — while keeping One Published Crate and zero breaking changes for default users.
3. **PR 3 — Cut `slice::sort` monomorphization bloat in `analysis_neutral`, `internal_core`, and `ir`.**
   - Add a small shared helper (e.g., `sort_by_key_stable` / `fn(&T, &T) -> Ordering` or index-permutation sort for cold canonicalization sites) and replace the highest-multiplicity `.sort_by` closure sites in `analysis_neutral` (**182** copies), `internal_core` (**101** copies), and `ir` (**81** copies), proving byte-identical fact dumps with `cmp` and measuring LLVM IR line reduction with `--emit=llvm-ir`.
   - *(Strategic follow-up after these three small PRs: L1 thin-SDK feature spike + E3 snapshot-tax benchmark inside the single `polint` crate.)*
