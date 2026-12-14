# Share validated syntax, not the cache directory

**Original recommendation at `e04d0673`.** For the subsequent implementation,
see [cache controls](../../docs/CACHE.md) and [test results](VALIDATION.md#implementation-checks).
Leave `POLINT_CACHE_DIR` unset
across `oaiz` worktrees. It is a relocation switch for a whole working area,
not an isolation mechanism. Share immutable, verified Go and TS/JS syntax in
a private **per-user store partitioned by local Git repository and analysis
subroot**, with a single bounded budget across partitions. Keep mutable state,
executables and scratch out. Start opt-in and only switch the local default
after differential and latency gates. Keep CI checkout-local.

## The evidence that changes the design

1. **14.53 GiB really was present** in the surveyed analysis and layer files.
   But 454,310 analysis files had only 19,596 distinct byte strings, while
   115 blobs had 107. Deduplicating *whole* layers is weak on edited branches.
2. The exact 74,234-file example is older than this checkout. Its two live
   layers describe 20,760 files. Eight of ten blobs were unreferenced
   (**814 MiB**); 74,225 loose parser entries included repeated generations
   and only 18,960 distinct byte strings. It's not fifteen records per Go file.
3. **0.6.0 already uses binary syntax.** Re-encoding the historical facts cut
   ~2,159 MiB logical to ~529 MiB before compression (excluding the small
   manifests/timings on the binary side). The equivalent one-generation
   binary loose rows + layers are ~188 MiB block-rounded. Don't implement
   JSON → binary again or expect this migration to remove old loose JSON.
4. An identical second root hit both layers. Changing 2 of 400 files then
   returning to the first branch missed and rewrote both layers, without
   adding loose files on return. A plan-only change followed by a layer miss
   added **400** files. Multi-process races sometimes preserved both versions;
   that is not a retention policy.
5. Zstd 1 cut two live binary blobs from 64.63 to 25.34 MiB, but added
   ~47–51 ms serial expansion beside ~38–57 ms typed decode. Retaining
   only useful generations **before** compressing them is the lower-risk bet.
   No end-to-end speedup or zero-regression result has been established.

See [measurements and limitations](MEASUREMENTS.md) and [code audit](RESEARCH-ANALYSIS.md).
The previous `2e7b57e9` observations were directionally right, but not every
category was active, unbounded, JSON, or even in `CacheManagedCategory::ALL`.

Two useful [precedents, checked in source](REPO-INDEX.md): Go trims paths
from some build identities and rate-limits recency updates, but its age sweep
is not a byte ceiling. golangci-lint first has the inspected relative-position
logic in **v2.13.2**, not v2.13.0. It changes both filename hashing and how
cached locations are read back. Allowing parallel runs alone does neither.

## Where should data live?

| Design | Fresh linked worktree | Isolation and lifetime | Verdict |
|---|---|---|---|
| Today's `.polint/cache` | Cold facts | Simple ownership and Actions; duplicates survive until checkout removal | Keep for fallback, CI, local-only data |
| One shared `POLINT_CACHE_DIR` | Some hits | Stale scans, mixed versions, scratch races, shared Cargo target/stamp, global destructive maintenance | Reject |
| Store bytes in `$GIT_COMMON_DIR` | Reuses main + linked trees | Pollutes Git administration, permissions and filesystem follow repo, no easy machine-wide cap | Use as **identity**, not storage |
| One global cross-repo content space | Also reuses unrelated clones | Largest potential reach; much stronger input, privacy, collision and eviction obligations | Defer; not needed to solve this case |
| User cache + hashed common-dir/subroot namespace | Reuses main + linked trees automatically | Clean Git state, one user budget, no remote URL inference; moves are misses | **Choose** for trusted local Git |

Use the platform convention already implemented in `cache/rules_store.rs::platform_cache_dir`,
not its executable directory: macOS `~/Library/Caches/polint/`, Windows
`%LOCALAPPDATA%/polint/`, otherwise absolute `$XDG_CACHE_HOME/polint/` or
`~/.cache/polint/`. Hash the canonical common dir and project subpath only
for **routing**. Source keys never include that absolute path. Main must
participate before the first linked tree exists. Other clones, subprojects,
forks and copied `.git` metadata should not silently converge by URL.

## What goes into it?

| Technique | Benefit | Cost / reason to stop or advance |
|---|---|---|
| Multi-generation manifest + binary loose syntax, limited by reachability and recency | Keeps current fast PLFC hit path; easiest A/B win | Still double-stores facts, high inode count and O(files) fallback on edits. First production candidate. |
| Only loose entries, directory fan-out | Good edit locality, easy GC | Still thousands of opens and block tails; removes fast sequential hit. Don't default without timing. |
| Only whole blobs | Few opens | One changed source loses all file-level fallback. Reject. |
| Stable path buckets, immutable packs, small manifest | Many fewer opens; share unchanged buckets across branches; ~56 MiB rounded for three pairs in 256-bucket zstd proxy | Needs index, file-level recovery, deterministic IDs, bounded fan-out. Prototype if first candidate misses footprint or latency gates. |
| zstd 1 on large payloads or chunks | High density, especially cold tiers | Expansion may double codec work; tiny-file block floor persists. Benchmark parallel frames or cold-only rewrite; not default yet. |
| zstd 3, dictionary, binary delta chain | Potential incremental density | Level 3 saved ~2.3 MiB more on the live pair; extra encode CPU. Dictionary generations or dependency chains complicate recovery and GC. Defer. |
| postcard/bincode/rkyv | Alternative representation or borrowed reads | Existing PLF1/PLFC is measured; conversions to owned DB facts and validation still needed. No head-to-head evidence for switching. |
| SQLite rows/index or append-only packfile | Fewer inodes; transactions or batched I/O | SQLite reintroduces production dependency, writer/checkpoint cost; append/compact requires reader epochs. Neither needed initially. |

The central distinction is **reuse vs retention**. An invalidation plan answers
whether B can use A. It says nothing about whether A will run tomorrow.
Each exact generation should remain addressable until pressure or age evicts
it. Never save a second set of “better” results alongside the one rules use.

For scale, 20 distinct pairs at the measured binary size would cost about
1,293 MiB for whole blobs alone; 20 copies of **both** representations would
cost about 3,759 MiB rounded. These are arithmetic scenarios, not measured
branch hit rates. A 2 GiB ceiling works by sharing unchanged file records and
evicting cold generations, not by promising to retain every active branch.

## What `oaiz` can do

**Today:** keep default roots and the existing user-level rule-host store on
trusted local disk. Check the version actually running; compare before/after
an upgrade to a build containing `dde45f23`. In a quiescent worktree, with
overrides checked, inspect and preview *each* affected category:

```sh
polint --version
polint cache status --format json
polint cache prune --category layers --max-size-mb 512 --dry-run
polint cache prune --category analysis --max-size-mb 512 --dry-run
```

Those are independent preview limits, **not** an LRU or a suggested scheduled
job. For a retired checkout or once at a format cutover, the corresponding
`polint cache clean --category layers` and `polint cache clean --category analysis`
discard regenerable data (including timing/memo state) and cost a cold refill.
Stop users of that root first. Do not blanket-clean all categories, symlink
directories together, or assume upgrading deletes the old file cache. No
developer cache was cleaned by this research.

**Pilot proposed in this study:**
`POLINT_FACT_CACHE=auto POLINT_FACT_CACHE_MAX_MB=2048 polint check` on the main
checkout, then identical policy in linked trees, **no** common `POLINT_CACHE_DIR`.
`POLINT_FACT_CACHE=local` for rollback. Once validated as default, set nothing.
These names were not available at the studied revision. See
[implementation issues](RECOMMENDED_IMPLEMENTATION.md) for precise precedence,
CI and migration. A first check still discovers/hashes sources, restores facts,
may run sidecars or compile a host, and executes rules; it is not “instant.”
