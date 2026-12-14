# What occupied the disk, and what compression costs

**Observed, 2026-12-14.** Read-only survey of existing `oaiz` artifacts on
one Apple M5 Pro, macOS arm64. No repository sources, filenames, cache keys,
payloads or diagnostics are published here. MiB = 2²⁰ bytes, GiB = 2³⁰. The
reported 74,234-file example was available **exactly**. Its two manifests say
`created_by_polint = 0.5.0`; that is not the installed CLI (0.5.4) or this
checkout (0.6.0). The manifests identify their own writers, not the writer of
every loose file. See [audit](RESEARCH-ANALYSIS.md) for what changed.

## Population, not a projection from one checkout

Across the local `oaiz` worktree parent, 69 directory entries and 41 matching
`.polint/cache` roots were present at enumeration, not the previously reported
73 worktrees. This was a live, non-atomic sample; two scans had no file read
errors. Only the three indicated directories were counted; no Cargo or
semantic data was needed. Hashes are SHA-256 over exact on-disk bytes.

| Area | Files | Logical MiB | Distinct names | Distinct contents | MiB if each content stored once |
|---|---:|---:|---:|---:|---:|
| analysis | 454,310 | 6,798.18 | 220,127 | 19,596 | 355.66 |
| layer manifests | 29 | 26.12 | 28 | 28 | 24.37 |
| layer blobs | 115 | 8,049.53 | 107 | 107 | 7,941.23 |

Together **14.53 GiB logical, 15.49 GiB reported allocation**. `st_blocks × 512`
is not exclusive physical ownership on a cloning filesystem. Status measures
`metadata.len()` (`cache/mod.rs:999`), not allocation. Duplicate names differed
in 42 consecutive same-name comparisons, **all `rule-timings-v1`** on a second
pass. The two large analysis directories (73,922 and 74,234 entries) shared
20,539 names. Their manifest-referenced layers had 11,508 common `(path, hash)`
pairs out of 11,575 and 20,760 respectively, **different scan scopes**.
Names are not proof of reusable answers. Deduplication by bytes is a storage
lower bound, not a semantic key or a hit rate. The striking contrast: file
contents repeat heavily; whole-layer blobs almost never repeat across edits.

## The 74,234 files explained

| Analysis schema | Count | MiB | Unique byte strings | Observed write cohorts (local mtime, Dec 13) |
|---|---:|---:|---:|---|
| `go-facts-v3` | 39,710 | 776.18 | 9,580 | 5,206 + 6,850 + 1 + 9,180 + 9,225 + 9,248 |
| `ts-facts-v16` | 34,515 | 298.70 | 9,380 | 11,496 + 11,507 + 11,512 |
| `rule-timings-v1` | 9 | 0.002 | 9 | four minute buckets |

The final three Go and TS cohorts line up by minute (13:42, 20:20, 21:05)
and count with three large pairs of syntax blobs. The two remaining manifests
reference **9,248 Go + 11,512 TS/JS = 20,760** rows. All ten blobs together
have 20,766 distinct relative paths, 21,374 distinct `(path, content_hash)`
pairs, 39,709 Go rows and 34,515 TS rows. The other four Go blobs have
5,156, 5,156, 1,694 and 50 rows. **Eight unreferenced blobs cost 814.31 MiB**
(75.1% of all layer bytes); the two referenced blobs cost 266.80 MiB plus
3.15 MiB in manifests. Unreferenced means unreachable through the two recorded
manifests, not necessarily safe to delete while writers run.

This is **not 15 entries per current source**. There are 3.58 parser files per
last-referenced row, not 15, and just 18,960 distinct serialized parser
payloads (300.50 MiB, 74.5% fewer objects). Identical syntax facts can also
come from different source files. A re-encoding check found a matching loose
fact payload for every one of the 20,760 referenced rows; this is content
overlap, not a path/key join. There were no diagnostics in any of the ten
decoded syntax blobs, no absolute `relative_path` rows, and no literal
`/Users/` or worktree-parent path prefixes in those 74,246 JSON artifacts. This says
nothing about sidecar failures, Windows paths, or caches containing diagnostics.

**Inference, high confidence:** accumulated key variants, not fixed per-file
fan-out. A layer miss visits all selected files of that language; the file key
also includes config, rule/options, plan, engine and parser. One changed salt
can rewrite the entire set. `v0.5.0`'s `go/adapter.rs::analyze_go_source_file`
and TS equivalent store schema, diagnostics and facts, not the constituent
salts. A filename is a one-way summary for this investigation: mtime, matching
counts and equal bytes cannot tell which profile, commit, version or path filter
produced a variant. Do not assign each cohort to a Git commit. The real
controlled plan-only experiment is below.

## Storage experiment

For every artifact independently, read bytes, compress via CPython 3.14.7
`compression.zstd` (libzstd 1.5.7, explicit level, default options, no trained
dictionary), decompress and assert equality. Raw allocation is measured;
**all transformed allocations are estimates**: sum `4096 × ceil(bytes/4096)`
per file, excluding directories, indexes, metadata and filesystem compression.
33,448 analysis files already fit in one 4 KiB block.

| Original JSON, entire history | Logical / allocated MiB | zstd 1 logical / rounded | zstd 3 logical / rounded |
|---|---:|---:|---:|
| analysis incl. timings | 1,074.88 / 1,241.73 | 170.55 / 368.61 | 173.76 / 372.78 |
| layers incl. manifests | 1,084.26 / 1,084.29 | 136.20 / 136.23 | 137.26 / 137.28 |
| total | **2,159.14 / 2,326.02** | **306.75 / 504.83** | **311.02 / 510.06** |

That's **7.04× logical but only 4.61× block-adjusted** at level 1. It is not
the gain available on top of current polint. Nor is it necessary to adopt a
third serialization format: `dde45f23` already replaced the main JSON path.

### Re-encode those same facts with this checkout

Use the release-built, unmodified `encode_cached_file_binary`/`decode_cached_file_binary`
and `encode_syntax_layer_payload`/`decode_syntax_layer_payload` from `e04d0673`
on typed objects decoded from the old JSON. The Go and TS wire layouts match;
the harness used the same Go helper for both, preserving the original schema
strings. All 74,225 parser files and ten blobs round-tripped binary → typed →
identical binary; nine timing rows excluded. This isolates representation, not
new parsing: e.g. `ImportFact.syntax` now defaults on old JSON, and embedded
output digests are old values. **Do not import these as valid cache entries.**
No new manifests generated. Rows below are alternative views, not all additive.

| Re-encoded workload | Plain logical / rounded MiB | zstd 1 | zstd 3 |
|---|---:|---:|---:|
| All loose parser entries | 262.20 / 468.46 | 121.63 / 343.14 | 119.05 / 341.03 |
| All ten blobs | 266.46 / 266.47 | 105.36 / 105.38 | 95.89 / 95.91 |
| Both historical sets | 528.66 / 734.94 | 226.99 / 448.52 | 214.95 / 436.95 |
| Only two referenced blobs | 64.63 / 64.63 | 25.34 / 25.34 | 23.05 / 23.05 |
| Equivalent 20,760 loose rows | 63.44 / 123.31 | 29.54 / 93.59 | 28.93 / 93.09 |

One live generation of loose + whole-layer binary is **187.94 MiB rounded**
before manifests. Removing stale variants and duplicated representations can
beat a 5–10× reduction against the observed legacy history *without* compressing
hits. Not a forecast for the same number of live branches on 0.6.0. Comparing
the same historical population instead, binary + level 1 is ~9.5× logical,
~5.2× rounded versus old JSON, but only ~1.6× rounded versus plain binary.

## CPU experiment: do not make a hot read pay for archival compression

Rust 1.95.0 `--release --locked`, `serde_json` 1.0.157, `RAYON_NUM_THREADS=4`.
In memory, one warm-up, median of five wall times per operation, allocations
included, outputs dropped outside timer. Three runs shown as **ranges of the
three medians** to expose laptop load; no claims about p95. JSON encodes the
current typed object (Go 174,896,226 B; TS 106,510,571 B), decodes the original
bytes. File sample = sorted analysis filenames, every 16th starting at 0,
4,640 parser files, 67.36 MiB raw / 16.16 MiB binary. Single-threaded file
loop, parallel PLFC layer codec; this compares real implementations, not equal
thread counts. Excludes filesystem access, lookup, digests, fact restoration,
rule execution and process startup.

| Workload | JSON encode ms | JSON decode ms | Binary encode ms | Binary decode ms |
|---|---:|---:|---:|---:|
| File sample | 52–71 | 101–140 | 9–11 | 26–34 |
| Go 9,248 | 124–212 | 235–515 | 9–26 | 22–35 |
| TS 11,512 | 78–111 | 149–209 | 6–8 | 16–22 |

**Incremental compression cost**, not serialization: single-thread Python
one-shot frames, same warm-up/median protocol on live blobs (one JSON trial
series, two binary series; binary ranges). Includes binding/buffer overhead;
not a Rust streaming or parallel zstd benchmark.

| Workload | zstd 1 compress / expand ms | zstd 3 compress / expand ms |
|---|---:|---:|
| JSON file sample | 101 / 48 | 119 / 50 |
| Go JSON | 196 / 93 | 325 / 106 |
| TS JSON | 120 / 56 | 195 / 68 |
| Go binary | 63–67 / 30–31 | 120–139 / 34–35 |
| TS binary | 33–44 / 17–20 | 60–78 / 17–21 |

Across all 74,225 loose binary frames a single pass in each run cost
1.27–1.46 s compress / 0.58–0.68 s expand at level 1 (sum of individual
calls, not a normal check). Both referenced blobs together save ~39.3 MiB at
~47–51 ms extra serial expansion. Ignoring overlap, the avoided I/O must
cost that much, roughly an **effective read rate below 0.8 GiB/s** to break
even. Don't add these times to predict `check`; measure the whole path.

## Smaller object count: two pack experiments

1. Concatenate the live per-file binary records (4-byte length prefix, layer
   order, flush after reaching 1 MiB, separate languages). **61 packs**, 24.95
   MiB compressed / 25.06 rounded at level 1, vs 93.59 rounded loose. First
   pass ~113/53 ms compress/expand, second ~99/47 ms. Excellent sequential
   density; inserts can shift every later boundary.
2. Make partitions stable across branches: take the three largest Go and three
   TS blobs in ascending row count (the three mtime cohorts). Within each
   language use low bits of `stable_hash([relative_path])`, sort by that hash,
   concatenate hash text + little-endian u32 length + binary parser record,
   compress per bucket at level 1 and count each SHA-256-distinct pack once.
   Numbers are **incremental rounded MiB**, combined languages. This proxy
   measures fact churn; it omits full source identities and path tables. An
   edit leaving facts unchanged may appear free. Never use this as a real key.

| Buckets per language | First pair | Add second | Add third | Three pairs | New packs, third pair |
|---:|---:|---:|---:|---:|---:|
| 16 | 27.01 | 27.20 | 27.32 | 81.53 | 32/32 |
| 64 | 27.29 | 27.22 | 18.16 | 72.66 | 76/128 |
| 256 | 28.08 | 20.30 | 7.96 | 56.34 | 115/512 |
| 1,024 | 31.71 | 10.07 | 3.87 | 45.64 | 125/2,048 |

256 is a useful **trial point**, not an optimum. More buckets reduce churn
but cost opens, blocks and metadata. Compare against keeping uncompressed
binary and a bounded file cache before adding pack lookup or a compressor.
See [validation](VALIDATION.md) for how to reproduce and extend these probes.

## Does sharing actually hit? Controlled experiment on 0.6.0

Temporary release harness called the real syntax providers, `Cache::default_for_repo`
and `CacheAnalysisCache`, two absolute roots, one absolute `POLINT_CACHE_DIR`,
two Rayon threads per process. 200 Go + 200 TS synthetic files; B changes one
return value and one TS initializer. Same relative paths, constant config and
rules. Only the plan salt changes in the last three rows.

| Request | Layer hits / writes | Loose files after | Manifests / blobs after |
|---|---:|---:|---:|
| A, plan 1 | 0 / 2 | 400 | 2 / 2 |
| A bytes under other root | 2 / 0 | 400 | 2 / 2 |
| B, plan 1 | 0 / 2 | 402 | 2 / 2 |
| A, plan 1 again | **0 / 2** | 402 | 2 / 2 |
| A, plan 2 | 2 / 0 | 402 | 2 / 2 |
| B, plan 2 | 0 / 2 | **802** | 2 / 2 |
| A, plan 2 | 0 / 2 | 804 | 2 / 2 |

Then ten alternating A/B batches at four processes followed by ten at eight,
plan 1 on the same cache. 4-way: 32/40 runs hit both layers, seven missed
both, one hit one. End state **4 manifests / 4 blobs**. 8-way: 80/80 hit
both, still four of each. No invalid reads reported, differing provider digests,
diagnostics or literal temporary-root prefixes in resulting binary files.
**Not a safety proof:** overlapping misses can both publish after their scans,
then exact hits stop scanning. The 8-way run started in that favorable state.
No CLI builds, real rules, sidecars, prune, faults or deterministic race barriers
in this experiment. It reproduces both eviction and schedule-dependent survival.
