---
status: complete
---

# Quick task 261203-cmp: summary

## Change

- `tests/js-analysis-bench/compare.py`, run as `bench.py compare` and
  `make js-bench-compare [BASE=<rev>]`. It exports the base revision with
  `git archive` under `target/js-bench-compare/<commit>/`, builds the
  fact-dump binary there in its own target directory, dumps every package
  with both engines in turn, and scores both with this checkout's `Facts`,
  recordings and matching rules. Output: one table per plan (no types; typed
  when a TypeScript compiler is set) with recall, precision and F1 per
  package and tier and the change in points, a loss in bold; a cost table
  (instructions from `perf stat`, or CPU seconds where `perf` is not
  allowed); and one line each for wrong exact targets, lost edges and
  heuristic edges.
- `bench_matrix.measure` also returns the CPU time of the measured process.
- The report states no target and no gate: `## Recall targets` is now
  `## Pooled recall` (measured numbers), the held-out gate is now
  `### Held-out set beside the tune set` (both sets and the difference, no
  verdict), a low-coverage package is marked and no longer left out of a
  pooled number, and the stored-size and stitch-time ceilings are gone from
  the opt-in package-graph sections.
- `research/package-graphs/TARGETS.md` gives the measures as measured at
  v0.5.3 and v0.5.9. The bench README documents the standard report.

## Verification

- `bench.py selftest`: the comparison's counts, F1, bold losses (also one that
  rounds to 0.0), lost-edge list, wrong exact target, heuristic totals and
  cost row on a synthetic package; pooled recall without a verdict; the
  held-out summary pooling a low-coverage package.
- `make js-bench-compare` against the merge-base (the two engines are the
  same): every change is +0.0, 0 edges lost, 0 wrong exact targets, and the
  pooled numbers equal the committed baseline (tune 47.5% exact, 75.0% exact
  plus conservative; held-out 32.3% and 88.1%).
- `make js-bench` regenerated the baseline; no score moved.

## Notes

- `perf` is not allowed on the development host (`perf_event_paranoid = 4`),
  so the cost table there counts CPU seconds. With the same engine on both
  sides and other jobs on the machine, CPU seconds differed by up to 10% on
  the small packages and wall time by more: read the cost table with the load
  line under it.
