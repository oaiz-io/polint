# Primary documentation ledger

Accessed 2026-12-14. Living documents unless versioned below; consulted
online, summarized here, no copies redistributed. Implementation snapshots
are indexed separately in [REPO-INDEX](REPO-INDEX.md). No paper was used to
predict compression or latency; the local workload is the deciding evidence.

| Publisher / document | Type and revision | What was used / limits |
|---|---|---|
| Git project, [git-rev-parse](https://git-scm.com/docs/git-rev-parse) | Official reference, live | `--path-format=absolute`, `--git-common-dir`, `--show-toplevel`; command also exercised locally on Git 2.54.0. No promise of identity across clones. |
| Go project, [disk cache](https://go.dev/src/cmd/go/internal/cache/cache.go) | Implementation docs; version pinned in repo index | Coarse recency and trim cadence, not a byte ceiling. |
| GitHub, [dependency caching reference](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching) | Actions docs, live | Exact vs fallback keys, branch visibility and cache access. Avoid sensitive data in shared archives. Current polint contract comes from local YAML/tests. |
| freedesktop.org, [XDG Base Directory Specification](https://specifications.freedesktop.org/basedir/latest/) | Specification 0.8, 2021-05-08 | Absolute cache home, fallback and nonessential data. Follow polint's own platform mapping. |
| SQLite project, [Write-Ahead Logging](https://www.sqlite.org/wal.html) | Official engine docs, live | One writer, local sharing and WAL lifecycle. Only an alternative and a test backend here. |
| Python Software Foundation, [compression.zstd](https://docs.python.org/3.14/library/compression.zstd.html) | Python 3.14 API | One-shot independent frames used in the experiments. Not evidence of native Rust overhead. |
| Meta / Zstandard, [API reference](https://facebook.github.io/zstd/zstd_manual.html) | Official codec reference, measured libzstd 1.5.7 | Frame sizes and decoder limits. Don't allocate from unchecked input size. |

Search trail: local caller/format inventory first; Git common dir, Go `Trim`
and `BuildTrimpath`; compare golangci-lint stable tags around 2.13; inspect
CI archive behavior, WAL and codec specifications. Rejected benchmark claims
without matching workloads and the assumption that one JSON sample describes
today's deployed binary format.
