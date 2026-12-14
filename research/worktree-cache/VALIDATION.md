# Reproduction, checks and release gates

## Pre-implementation study on 2026-12-14

- Compared reported revision, `v0.5.0` and checkout; followed actual disk
  callers rather than inferring from `*cache_key*` names. Inspected both
  host paths, test caches, GitHub Action scripts and contract tests. Checked
  CLI help with the installed 0.5.4. Verified common-dir resolution in this
  linked checkout and checked upstream source hashes in [REPO-INDEX](REPO-INDEX.md).
- Ran a read-only inventory, SHA-256 deduplication and second mismatch pass;
  measured compression on real data, typed release codec round-trips, pack
  sensitivity, sequential relocation and 4/8-process adapter probes. See
  [results](MEASUREMENTS.md). No `oaiz` rule host or repository program was
  executed; no cache entries were removed, imported or published there.
- Those probes alone were not a workspace test run, an Actions job or a
  validation of the proposed GC.

## Implementation checks

Tested the changes on top of `e04d0673` on macOS arm64, 2026-12-14.
The implemented design differs from the earlier proposal: it uses the
existing binary codec, atomic single-file snapshots and per-file records,
not split manifests/blobs or compression. Cleanup uses a shared gate and
soft accounting, not pre-reserved write credits. See [architecture](../../ARCHITECTURE.md#cache-boundaries).

Repeat the checked-in regressions with `cargo test -p polint --locked
--all-features --lib cache::` and `cargo test -p polint --locked --all-features
--test cli -- shared_syntax::`. The CLI cases use private home directories and
real linked worktrees, including a built rule host. Compare parser diagnostics
and metric samples with caching disabled, check record identities across
branches, corrupt both cache levels, test local maintenance and fallback, and
hold shared and exclusive leases in another process during size pressure.

Additional release probes used disposable repositories and isolated user caches:

- **75 checkouts:** a primary and 74 linked worktrees, 100 synthetic Go and
  100 TypeScript files, with one distinct earlier-sorting file added per
  language to each linked tree. Eight concurrent processes ran four rounds
  of `facts sample --cap function_metrics --limit 500`, plus a primary recheck
  each round. All 304 reports matched their checkout's `--no-cache` output.
  The first two rounds retained all 348 file records and 150 snapshots without
  replacing the initial 200 files or rewriting snapshots on the second pass.
  Changing the target from 2,048 to 2 MiB reduced the charge from 3,264,512
  to 1,691,648 bytes by the end, retaining 348 file records and 22 snapshots.
- **Interruption:** killed eight processes writing the same 2,400-file synthetic
  TS input after 104 records were visible, then overwrote the gate journal
  with four bytes. Subsequent 8/4/8-process rounds and one final check matched
  the uncached sample 21 times, with 2,401 entries and no abandoned temporaries.

### Same-binary comparison on sampled source

Used the release CLI with four jobs and a prebuilt, generated thin SDK rule
reporting `Functions` and `Imports` counts. Copied 2,500 Go and 2,500 TS/TSX
files (34,804,341 source bytes) from `oaiz` into an isolated repository.
Sampled tracked regular files up to 512 KiB with a seeded shuffle (41),
flattened names preserving suffixes, and hard-linked the inputs in seven
linked worktrees. Unlinked files before editing. No original project rules,
builds, config or sidecars were used. This is a mixed-language syntax probe,
**not** an end-to-end benchmark of the original project.

`polint check --format json --fail-on none` wall times in milliseconds, with
30 paired warm trials, order randomized and balanced between modes. The
cold observation is an empty syntax store, not cold OS caches or a host build.

| Mode | Cold | Fresh identical linked tree | Warm median | Warm p95 (nearest rank) |
|---|---:|---:|---:|---:|
| `POLINT_FACT_CACHE=local` | — | — | 440.5 | 557 |
| Auto | 1,449 | 495 | 435.5 | 579 |

The shared p95 was 22 ms higher. A separate 14-pair alternating run gave
394 ms shared vs 379 ms local median, 1,394 ms cold and 408 ms fresh linked.
These samples vary; they don't establish a warm speedup or rule out a small
regression. Changing 12 Go and 13 TS/TSX files in a linked tree took 561 ms
in the 30-pair run. All 5,000 initial file inodes remained, with exactly 25 new
records. Each of seven trees then had its own edited variant of those files.
Five rounds of eight parallel checks (two at 2,048 MiB, three at 55 MiB)
matched their uncached JSON byte for byte. The smaller budget kept all 5,175
file records and two of 16 snapshots after the third round (43,933,696 bytes);
a subsequent primary check left one snapshot (39,092,224 bytes).

In a separate run, populated checkout-local caches with the same code and
inputs, starting each local scenario empty. Counted regular `*.bin` data files
under `analysis` and `layers`, including local manifests. Summed `st_blocks ×
512`; the totals matched the 4 KiB estimates on this machine. Excludes
directories, journal, rule timing files, host artifacts and other caches.
Both comparisons retain **all** eight checkouts' answers before pressure.

| Eight checkouts | Local files | Local allocated bytes | Shared files | Shared allocated bytes | Local / shared |
|---|---:|---:|---:|---:|---:|
| Identical | 40,032 | 419,430,400 | 5,002 | 52,097,024 | 8.05× |
| 0.5% changed in each linked tree | 40,032 | 419,430,400 | 5,191 | 185,737,216 | 2.26× |

Whole snapshots still scale with distinct source sets. The divergent case
does not reach 5× at equal retention. The 55 MiB result is not an equal-work
storage comparison: subsequent misses may rebuild snapshots from file records.
Other platforms, a full rule pack and long-lived workloads remain unmeasured.

## Repeat the probes

Use a private read-only snapshot, not a live user's cache for destructive
tests. Never publish source-derived data or raw paths. The original population
can change; compare counts and manifest versions before comparing timings.

1. Inventory regular files (no symlinks) in each `analysis`, `layers/manifests`
   and `layers/blobs`; sum length and `st_blocks × 512`, group by directory,
   name, SHA-256 of bytes, top-level schema and minute of mtime. For legacy
   JSON form the reachable set from `payload_digest.value` of parsed manifests.
   Check for malformed and missing records separately; keep unknowns out of
   deletion candidates. Compare `files[].relative_path` and `content_hash`
   across blobs and roots. Scan for producer-root prefixes; this is a negative
   check, not a sanitizer. Don't decode binary as JSON.
2. Independently `compress(raw, level=1)` and `level=3` with Python 3.14
   `compression.zstd`, verify `decompress(frame) == raw`, sum frame lengths
   and separately round each up to 4,096. Use `perf_counter_ns()` around
   each codec call; no disk reads or assertions inside. To repeat typed
   timings, use an isolated `git archive e04d0673` with workspace sources,
   `cargo build --release --locked -p polint --bin polint` and an ephemeral
   entry point in the adapter's module scope. No new crate needed.
3. Decode legacy file records as `analysis_api::CachedFileAnalysis` and blobs
   as `SyntaxLayerPayload`/`SyntaxLayerFile` with the old serde derives on the
   archive copy. Do not modify the wire encoders. Confirm the identical Go
   and TS layouts first. For files pass `(schema, diagnostics, Some(facts))`;
   for layer rows pass their optional facts and the language's file schema.
   Decode each binary result with the paired decoder and assert re-encoding
   equality. Feed only length-delimited records over a private pipe to the
   compressor; send aggregate counters, not data, to the terminal. For CPU
   timings use the fixed sample in [measurements](MEASUREMENTS.md), time
   collecting results with `Instant`, `black_box`, and drop outside the timer.
   For stable packs reset the per-bucket buffer per snapshot, **not** the
   set of previously charged digests; compare only within a language.
4. For the controlled probe, use a temporary store and temporary distinct
   roots. `AnalysisDb::new`, `add_file` on `backend/f{index}.go` with a
   package and function returning an integer, `web/f{index}.ts` exporting an
   integer constant, for indices 0..199. Only index zero varies between 1
   and 2. Run `analyze_with_plan_options_and_cache_stats` in each adapter
   against one `CacheAnalysisCache::new(Cache::default_for_repo(root,true))`
   per process, `parallel=true`, config/rules strings fixed, plan `1` or `2`.
   Record `cache_stats`, provider digests, diagnostics and file counts. Use
   the request table, then alternate `(batch + process_index) % 2` with a
   barrier between batches. Run independently from any production cache.

## Must pass before exposing sharing

These are **proposed acceptance criteria**, not measured results or owner-set
requirements. Include a real external temp-repo rule pack using only
`polint::sdk::prelude::*`, `#[polint::rule]` and `polint::runner::run_cli`.
Compare `polint check --format json` against `--no-cache` in each root; omit
only documented timing/cache telemetry. Assert diagnostics and typed facts,
not just exit status, byte counts or a reported hit.

| Test | Expected outcome |
|---|---|
| Primary → linked → primary, different absolute prefixes, same bytes, renamed directory, nested project and non-Git | Reuse only within intended namespace. Two unrelated repos and two projects under one common dir do not collide. No Git metadata writes. |
| A/B/A, one edit per language, different branch names and identical SHA with dirty/untracked changes | Both generations hit when retained; edits invalidate the right membership; changes never hidden by branch/commit. Repeat with inserted earlier files to stress ID remap. |
| Parser errors, imported literals that look like paths, labels, structured evidence, suggestions, fixes, stable IDs and SARIF | Current-root or relative locations throughout; user strings unchanged. No producer location leaked. Include spaces, non-ASCII, symlinks, case sensitivity, drive/UNC paths. |
| Config, rule option, plan, parser/engine version, language mode, generated sources, profile, extension/model mutation | Required keys change, unaffected pure syntax can hit after proof. No reuse of unknown, unsupported or weaker-tier facts. No user rule diagnostic cached as parser output. |
| Go nested/multiple modules, checked-in vs temporary workspace, tags/tests, replacements, GOOS/GOARCH, scope, tool binaries; TS project references, `extends`, installed declarations, Node/compiler, missing setup | No stale providers, different toolchains or missing environment reusing results. Compare provenance, call graph composition, exact/conservative tiers and capability diagnostics. Keep unproven families local. |
| Same-key, cross-key and old/new version writers, 1/4/8 processes, concurrent read/status/prune/clean, repeated start and crash | No torn payload, stale unlink, foreign deletion, dangling live reference, lock-file replacement or deadlock. Inject barriers after blob publish, before manifest publish, after validation, before unlink and during accounting updates. |
| Two manifests one blob; stale orphan; broken ref; corrupt/missing ledger, invalid digest/offset/count, decompression bomb, out of space, read-only store, clock skew and lock denial | Safe miss, no unbounded allocation, no partial DB restore. Charge once, delete only last reference, recover after interruption. Unknown files untouched. No repeated publish of unreadable oversize entries. |
| Tiny cap, 1/2 GiB caps, 75 namespaces/worktrees, continuous writers, lowered cap, long-lived reader, aborted reservation | No new admitted bytes beyond credits. Busy/full may skip. Once quiescent and a maintenance run succeeds, ≤ target after pressure or explicit non-reclaimable debt. No cron and no full walk on a normal hit. |
| CI local, explicit env and override precedence, multiple working directories, legacy binary, Actions cache disabled, untrusted PR, exact and prefix hits | Run `cargo test -p polint --test github_action_cache --locked` and category/role parity tests. Never save a user cache, publish imported entries to it, or prune an in-use compiler target. |

## Latency and size decision

On a consenting fixed `oaiz` snapshot, compare same-release default local
binary vs shared raw, shared compressed and pack prototypes. Run cold, same
tree warm, identical new tree, 0.5% changed, 10–20 branch rotation and 40–75
resident trees. Hold rule build cache, source sets, jobs, power and toolchains
fixed. Separate build time, page-cache effects and adapter from check times;
randomize order, ≥30 paired warm trials, then 1/4/8-process contention and
pressure runs. Capture p50/p95 wall time, CPU, peak RSS, reads/opens, bytes
and objects, file and layer reuse, admission skips, lock wait and GC pause.
Check both logical and allocated totals including metadata after quiescence.

Suggested gates: **zero semantic deltas**, no statistically credible warm
regression (flag >5% p50 or p95; report uncertainty), no unbounded growth,
≥95% of eligible unchanged records reused on an edited worktree and an
identical fresh tree near same-tree warm after separating host builds. Aim
for ≥5× allocated reduction versus the legacy workload while also reporting
the gain vs current binary at **equal retained work**. A small cache that
reparses on every edit fails. No 10–50× or near-instant claim until measured.
