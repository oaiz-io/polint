---
status: complete
---

# Quick task 261203-rfn: summary

## Check

On the head of the previous step, the `CallGraph` view under the refined plan
equals the view under the base plan on all 15 bench packages: 0 call sites
whose targets differ, 0 whose precision differs, 0 whose open state differs.
The refined plan derived 5,754 summary-assisted rows on those packages and the
view served none of them.

## Change

`derive_summary_assisted_refinements` skips TypeScript and JavaScript sites.
Go keeps its summary rows. `Calls`, `ControlFlow`, `DataFlow` and `Events`
keep their providers. `bench.py compare --refined` adds the refined plan to
the standard report.

## Results (`make js-bench-compare --refined`, against the previous step)

- No table cell moves on either plan; 0 edges lost; 0 wrong exact targets.
- Refined plan, CPU seconds summed over the 15 fact dumps: 69.2 to 68.1
  (−1.6%); peak RSS summed 5,364 to 5,311 MB. Base plan: 29.4 to 29.1
  (−0.8%, noise: it derives no summary rows on either side).
- Heuristic raw rows of the refined plan: tune 46,600 to 46,364, held-out 52
  to 26 (copies of heuristic targets).

The refined plan is about 2.3 times the base plan in CPU seconds before and
after: its cost is the control-flow, data-flow and summary providers a rule
asks for, not its call rows.

## Left as it is

The bench still has a `refined` column. With this change it shows the base
plan's targets read from the raw rows, and it keeps the check that the two
plans agree. Folding the bench into one plan plus the typed plan touches
about a hundred places in `report.py` and its self-test and is not part of
this step.
