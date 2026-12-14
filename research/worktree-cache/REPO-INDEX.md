# Implementation sources

Inspected 2026-12-14. Paths in the audit are at the checkout revision, except
where tagged. External trees were shallow sparse clones in ignored `repos/`;
additional tags were inspected with `git show`/`ls-tree`. No mirror is part
of the deliverable. Use the exact commits to reproduce.

| Repo / revision | Commit | Paths and relevance |
|---|---|---|
| [polint](https://github.com/oaiz-io/polint) checkout 0.6.0 | `e04d06730ecff1a4dabe924d21c02e230dd7bbce` | `crates/polint/src/` symbols in [audit](RESEARCH-ANALYSIS.md), `action.yml`, `scripts/action/`, `crates/polint/tests/github_action_cache.rs`, `docs/CACHE.md`. |
| polint binary change | `dde45f232606e08465967a0e28dd7ea94eb0ef10` | `bin_codec.rs`, both adapters, `cache/mod.rs`, `analysis_kernel/incremental/layer_cache.rs`; JSON names survived format change. |
| polint reported base | `2e7b57e90815b8c5425feee6e4bd8649680ad6ee` | `cache/mod.rs:429`, `layer_cache.rs:308,600`, adapters and `crates/polint/Cargo.toml`. |
| polint `v0.5.0` | `338b570b5914f121f03b9bcd9b3b9198a531885d` | Legacy `CachedFileAnalysis`, `SyntaxLayerPayload`, `CacheKey`, stale manifest removal. Reconstructed format, not a release benchmark. |
| [Go](https://github.com/golang/go) `go1.26.5`, `repos/go` | `c19862e5f8415b4f24b189d065ed739517c548ba` | `src/cmd/go/internal/cache/{default.go:72,cache.go:337–430}`, `internal/work/exec.go:271–309`. User cache, at-most-hourly mtime refresh, daily `trim.txt` sweep with five-day threshold plus grace. `-trimpath` changes origin inputs for build actions; toolchain/target still matter. Age trim alone is not a size cap. |
| [golangci-lint](https://github.com/golangci/golangci-lint) `v2.13.0`, `repos/golangci-lint` | `f838df1edb6265abbfa24f5cbb7381b21c735642` | `internal/cache/cache.go::computePkgHash` uses original filename, `pkg/goanalysis/runners_cache.go:45,117` stores/restores `issue.Pos`; `pkg/commands/run.go:486,625` parallel-run lock and binary/config/go.mod salts. |
| golangci-lint `v2.13.1` | `6d2288e072e6f9c9bca28180cae9ce58a049c912` | Same two `issue.Pos` copies; no `internal/cache/position.go`. |
| golangci-lint `v2.13.2` | `27774aaf853a4fd21f1dd5e69439459dc1b26e68` | `internal/cache/cache.go:169–179`, `position.go`, `pkg/goanalysis/runners_cache.go`. Module-relative key paths **and** `RelativePosition` on write, `AbsolutionPosition` on read (actual spelling). |
| golangci-lint `v2.14.0`, `v2.15.0` | `114493f9b3e7257d29e4130f2b4a4aadefbb6845`, `25c5369a93aacb8cccea0d46e1569ca4a194564d` | Spot-check only: same `internal/cache/position.go` Git blob as v2.13.2. |
| golangci-lint `v2.16.0`, `repos/golangci-216` | `4142a21e995c290ebc506d2009f7d12be660f01d` | `internal/cache/{cache.go:203,position.go:12}`, `pkg/goanalysis/runners_cache.go`, `pkg/commands/run.go:486,625`. Still guards current module, declines outside paths, exempts some filenames; not universal portability. |

**Correction:** the examined stable tags place that `RelativePosition` change
at **v2.13.2**, not v2.13.0. `--allow-parallel-runners` bypasses a command
lock, not a validity check or proof of coordinated GC. Borrow the distinction
between key normalization and location rehydration, not a performance claim.

Also inspected Cargo's pinned `oxc_span 0.129.0` release source,
`src/source_type.rs:607` (`Cargo.lock:1077`): filename, extension and TS
declaration mode; no absolute directory in `SourceType` construction.
