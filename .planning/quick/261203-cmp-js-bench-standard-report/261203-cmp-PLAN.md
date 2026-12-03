# Quick task 261203-cmp: the standard correctness report

Owner brief (T3, 2026-12-03): before the iteration-2 correctness steps, add one
command that compares a branch with `origin/main` and prints one standard
table, and remove the target and gate language from the bench.

Owner rules that shape it: no gates and no fixed % targets; 0 wrong exact
targets; nothing may go down per package and per tier (recall, precision,
speed), and a loss is never hidden; never tune on the held-out packages.

## Change

- `bench.py compare --base <rev>` (`make js-bench-compare BASE=<rev>`): builds
  the dump binary of `<rev>` in its own target directory, dumps every package
  with both engines, scores both with this checkout's scorer and recordings,
  and prints: recall, precision and F1 per package and tier with the change in
  points (a loss in bold), a cost table, and one line each for wrong exact
  targets, edges lost and heuristic edges.
- The report no longer states targets or gates: `## Recall targets` becomes the
  measured pooled recall, the held-out gate becomes the held-out numbers beside
  the tune set, and `research/package-graphs/TARGETS.md` and the bench README
  state measured numbers.

## Verification

- `bench.py selftest` covers the compare tables on synthetic dumps.
- `make js-bench-compare` run against the merge-base (identical engines: every
  change is 0.0 and no edge is lost).
- `make js-bench` regenerated; scores unchanged.
