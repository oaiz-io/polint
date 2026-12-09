# Measures, as measured

First written 2026-11-17 as a check of the targets of
[ITERATION-1-CLASSICAL.md](ITERATION-1-CLASSICAL.md). Revised 2026-12-03 on the
owner's rule: **there are no gates and no fixed % targets.** The aim is the
most correct edges the engine can give, with these three rules and nothing
else:

1. 0 wrong exact targets, always.
2. Nothing goes down: recall, precision or speed, per package and per tier. A
   change that loses an edge fixes it, or lists each lost edge and says why the
   net change is still a gain. A loss is never hidden.
3. No change is tuned on the held-out packages.

So this file states what was measured and how it moved. A change is reported
with the standard table of `make js-bench-compare`
([the bench README](../../tests/js-analysis-bench/README.md#reporting-a-correctness-change)):
recall, precision and F1 per package and tier, each with its change against
`main`.

"v0.5.3" is the committed baseline when this file was first written. "v0.5.9"
is the committed baseline `tests/js-analysis-bench/baseline/report.md` at
`0c5fde1a`.

## Accuracy

| measure | v0.5.3 | v0.5.9 | change | note |
|---|---|---|---|---|
| recall, exact plus conservative, no types, tune set pooled | 47.5% | 75.0% | +27.5 | Jelly static finds 84.5% of the same observed calls with no tiers, at 9 targets per site on async ([BASELINES.md](BASELINES.md)). |
| the same, per package | 0% to 60% | axios 84.4%, zod 59.1%, commander 94.0%, async 76.1%, chalk 77.8%, dayjs 91.1%, underscore 96.2% | | |
| recall, exact tier alone, no types | 44.5% | 47.5% | +3.0 | |
| recall with types, exact plus conservative | 61.4% | 76.7% | +15.3 | |
| Jelly on the same packages | static 84.5%, `--approx` 85.4% | not run again | | 13 wrong single-target and 5,811 wrong multi-target claims. |
| complete answers the run contradicts | 0 | 0 | 0 | |
| wrong exact targets at executed sites | 0, 0, 15 single and 2 multi (base, refined, typed) | 0 on every plan, tune and held-out | −15 on the typed plan | Rule 1. |
| executed-site precision, conservative tier, no types (a lower bound) | not measured | axios 90%, zod 43%, commander 94%, async 17%, chalk 100%, dayjs 100%, underscore 18% | | The bench also reports targets per site, mean and 95th percentile, per tier. |
| false-complete answers on hand-labelled constructs | 0 | 0 | 0 | |
| edges lost to code the engine does not read | 349 | 0 | −349 | |
| held-out recall, pooled, no types | no set | exact 32.3%, exact plus conservative 88.1% | | The tune set is at 47.5% and 75.0%. The two sets call different things; the difference is a measurement. The set is in [HELD-OUT.md](HELD-OUT.md); a package under 40% driver coverage is marked. |
| `Heuristic` edges, no types | 161 on commander, 0 elsewhere | 49,644 on the tune set (async 46,124), 334 on the held-out set | | A heuristic edge claims nothing; it is reported apart and never counted as exact or conservative. |
| budget events that discard derived edges | every package above ~1,000 call sites | none | | A budget event may stop a solve and mark the package graph incomplete; it may never remove an edge already derived or blank the result. |

## Cost

Times are from whatever machine wrote the baseline and move with its load;
compare them only between two runs on one quiet machine, which is what
`make js-bench-compare` does.

| measure | v0.5.3 | v0.5.9 | note |
|---|---|---|---|
| zod, fact dump, no types, time | 48.8 s | 4.8 s (`CallGraph` plan), 8.4 s (refined plan) | Jelly static does zod in 22.9 s inside docker. v0.5.3 also analysed zod's test files (1.7 of 3.1 MB), which the bench now leaves out. |
| zod, peak memory, no types | 3.8 GB | 0.76 GB (`CallGraph` plan), 1.19 GB (refined plan) | |
| axios, fact dump, no types, time | 2.1 s | 1.1 s (`CallGraph` plan), 2.1 s (refined plan) | |
| budget events on the tune set | present on axios (`points_to.max_dynamic_vars`, `solver.max_steps`) | none | |
| stitch time on a real tree against analysing it whole | no stitcher | 9% on axios (27 packages) and express (65), one run each, load average 20.8 / 12.4 / 8.6 on 32 CPUs; 10% and 7% on an earlier run at load 5.9 / 5.8 / 6.3 | Reading the stored graphs back and solving the union from nothing costs a tenth of the whole analysis. Building every package graph costs more than the whole analysis (5.0 s against 4.1 s on axios), but it is paid once per package version, not per program. Measured during iteration 1, not again at v0.5.9. |
| stored package graph, gzip, per MB of source | no package graph | 3.4 MB per MB on the axios tree, 3.6 on the express tree; 2.2 to 4.0 on the tune-set packages alone (zod 2.6), more on sources under 10 KB | Reference: Jelly's zod call graph is 0.18 MB gzip per MB of source. The constraints are about three quarters of the stored JSON, each written with its field names and its stable key in full; the encoding is the first thing to shrink. [STORAGE-A.md](STORAGE-A.md) has the reasoning. Measured during iteration 1, not again at v0.5.9. |
| `semantic_graph` provider (the walker's stage) | 91 to 95 s on axios under load | 0.2 s on axios, 12% of the refined plan's summed stage time | |

## Structure

Unchanged: stitched equals whole on the fixture and three real trees (measured so far on the fixture and two: axios, and express from the held-out set, compared only);
byte-identical package graphs across two scans and any thread count; every
edge carries stage, algorithm and tier; every open site a reason; every
guard a failing test and listed mutation checks.

Added:

- The package graph refuses to store a budget-exceeded solve, and the
  stitcher refuses to read one.
- Every exact-complete site stores its assumption ids ([TIERS.md](TIERS.md) (b)).
- The bench reports recall per tier (exact-complete, exact, exact plus
  conservative), executed-site precision per tier, targets per site, open
  sites by reason, and driver coverage per package, for the tune set and
  the held-out set apart.
- `make js-bench-compare` reports a change against `main` in one standard
  table, with the cost, the wrong exact targets, every lost edge and the
  heuristic edges.
