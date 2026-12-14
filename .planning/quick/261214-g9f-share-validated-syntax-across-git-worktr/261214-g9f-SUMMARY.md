---
status: complete
---

# Quick task 261214-g9f: share validated syntax across Git worktrees

The existing Go and TS/JS providers now serve `Imports`, `Functions`, metrics
and parser diagnostics from self-contained, validated binary generations and
per-file records in eligible Unix Git worktrees. Other cache roles stay on
their existing paths. CI, explicit roots and unsupported layouts stay local.
There is no automatic migration or deletion of old checkout caches.

`polint cache status` reports the shared syntax scope separately. A private
gate coordinates batch access, coarse touches, accounting and exclusive
cleanup. The 2,048 MiB target across repositories is soft. Busy runs can defer
trimming; missed entries are recomputed. See [controls](../../../docs/CACHE.md#shared-syntax-in-git-worktrees).

## Verification

- `POLINT_FACT_CACHE=local cargo test --workspace --all-features --locked --no-fail-fast`
  passed with six test threads, including 3,340 library tests, 204 CLI tests
  and 26 GitHub Action tests. Shared tests clear local/CI overrides and isolate
  their home directories. Two more CLI isolation cases were added afterward;
  all six shared CLI tests passed together without the outer override.
- Clippy with `-D warnings` passed for the workspace with all features and all
  targets, and separately for `sdk`, `engine`, `lang-go` and `lang-typescript`
  without default features. Formatting and `git diff --check` passed.
- Repeated stress exposed a status race with concurrently disappearing Cargo
  artifacts. Status now skips vanished entries, preserving other errors.
  The three concurrency/routing cases passed 15 consecutive repetitions.
- Release probes verified 75 checkouts, recovery after eight killed writers
  and a torn journal, 30 paired warm runs and 40 simultaneous-batch reports
  against uncached JSON. On the 5,000-file sample, eight identical trees used
  49.7 MiB vs 400 MiB local. Seven edited variants plus the primary used
  177.1 MiB vs 400 MiB. Warm median was close; shared p95 was 22 ms higher.
  See [method and limits](../../../research/worktree-cache/VALIDATION.md#implementation-checks).
