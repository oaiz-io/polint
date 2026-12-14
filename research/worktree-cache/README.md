# Cross-worktree cache research

**Question (2026-12-14):** Which polint artifacts can a second Git worktree
reuse without changing an SDK answer, diagnostic or execution boundary? How
much disk and warm time can that save, and how can concurrent runs stay
within a local budget? Copying repository-scale caches into short-lived agent
worktrees makes both cold work and abandoned bytes expensive.

**Status:** the original study describes the checkout at `e04d0673`.
The subsequent implementation shares binary Go and TS/JS syntax, not the
entire cache root. It uses self-contained generations and a soft budget
rather than a split manifest/blob store or unconditional compression. See
[current controls](../../docs/CACHE.md) and [implementation checks](VALIDATION.md#implementation-checks).

## Reading order

1. [Decision brief and what to do now](FINAL-REPORT.md)
2. [Measured disk use, codec timings, pack and concurrency probes](MEASUREMENTS.md)
3. [Source audit by category, key, payload and failure mode](RESEARCH-ANALYSIS.md)
4. [Implementation issues, retention protocol and migration](RECOMMENDED_IMPLEMENTATION.md)
5. [Reproduction and promotion gates](VALIDATION.md)

[Terms](STANDARD.md) · [Code sources](REPO-INDEX.md) ·
[Official references](PAPER-INDEX.md) · [Second-pass corrections](SUBAGENT-FINDINGS.md)

Related: [incremental validity](../incremental-query-engine/README.md) is
distinct from physical eviction. The [local semantic store](../local-semantic-store/README.md)
proposes durable indexed queries, not a requirement to put syntax blobs in
SQLite. Preserve [package graph](../package-graphs/README.md) identities,
evidence and composition; recorded execution and corrections are not disposable
syntax cache objects.

## Protocol

- Inspect `2e7b57e9` (reported) and `e04d0673` (checkout), all managed and
  adjacent caches, CLI/runner/extension paths, lifecycle inputs, and CI. Follow
  keys through actual reads, payloads, validation, publication and deletion.
- Include Go and TS/JS, source and derived facts, local builds, and future
  adapter admission. Exclude remote services, production edits and cache
  mutations in developer checkouts. Work on trusted-local versus imported
  data separately. Inspect real cache files read-only; publish aggregates only.
- Search terms: `CacheKey`, `CacheLayout`, `AnalysisCache`, `LayerCacheStore`,
  `POLINT_CACHE_DIR`, `trim.txt`, `RelativePosition`, `git-common-dir`,
  `zstd`, `WAL`, `cache restore`. Prefer implementation, tests, official
  specifications and measured bytes/timings over analogies or marketing.
- Deliver a decision brief, path/concurrency audit, measured storage and
  latency tradeoffs, implementation issues, failure tests and source ledger.
  Distinguish observed, inferred and proposed results. Do not equate codec
  timing with end-to-end check latency.
