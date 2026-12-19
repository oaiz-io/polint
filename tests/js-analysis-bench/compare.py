"""The `compare` step of the JS/TS analysis benchmark: the standard report.

It answers one question about a change to the analysis: against a base
revision, what moved, per package and per tier. It builds the fact-dump binary
of the base revision from a clean export in its own target directory, dumps
every package with both engines, and scores both with this checkout's scorer,
inputs and recordings, so the two sides differ in the engine only.

The output is the same Markdown every time:

  - one table per plan (no types; with types when a TypeScript compiler is
    set): recall, precision and F1 per package and tier, each with its change
    in percentage points against the base, a loss in bold;
  - one cost table: instructions (or CPU seconds where `perf` is not allowed),
    wall time and peak memory of each fact dump, base and branch;
  - one line each for wrong exact targets, observed edges lost against the
    base, and heuristic edges.

Nothing here is a gate on a percentage. The command fails only when a fact dump
fails or the branch claims a wrong exact target.
"""

from __future__ import annotations

import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
from collections import defaultdict
from pathlib import Path

import bench
import report

COMPARE_SCHEMA = "polint-js-analysis-bench-compare-1"
# The plan a rule reads without types: the rows the public `CallGraph` view serves.
NO_TYPES_PLAN = "base"
# The plan a rule that also asks for `Calls`, `ControlFlow` or `DataFlow` runs.
# Its call edges are the raw refined rows. It is compared only on request.
REFINED_PLAN = "refined"
PLAN_TITLES = {
    NO_TYPES_PLAN: "No types",
    REFINED_PLAN: "No types, refined plan",
    report.TYPED_PLAN: "With types",
}
# The table's tiers: (view, label, the claim tiers whose targets it counts).
VIEWS = (
    ("exact", "exact", ("exact",)),
    ("exact_conservative", "exact + conservative", ("exact", "conservative")),
    ("all", "all", ("exact", "conservative", "apart")),
)
# Views an observed edge may not leave. Exact-complete has no table row: it is
# the exact view at sites whose answer is complete, and a loss there is a claim
# the branch stopped making.
LOSS_VIEWS = (("exact_complete", "exact-complete"), *((view, label) for view, label, _ in VIEWS))
LOST_EDGES_LISTED = 40
POOLED = {"tune": "tune set, pooled", "held_out": "held-out set, pooled"}
TEST_BINARY_ARGV = ["cargo", "test", "-p", "polint", "--lib", "--all-features", "--locked", "--release", "--no-run"]


# ---------------------------------------------------------------------------
# the two engines


def git(*argv: str) -> str:
    return subprocess.run(["git", *argv], cwd=bench.REPO_ROOT, check=True, capture_output=True, text=True).stdout.strip()


def resolve_base(base: str) -> str:
    """The commit to compare against: `base`, or the merge-base with `origin/main`."""
    if base:
        return git("rev-parse", "--verify", f"{base}^{{commit}}")
    return git("merge-base", "HEAD", "origin/main")


def test_binary(root: Path, target_dir: Path | None) -> Path:
    """Build the release lib-test binary of the checkout at `root`; return its path."""
    env = dict(os.environ)
    if target_dir is not None:
        env["CARGO_TARGET_DIR"] = str(target_dir)
    completed = subprocess.run(
        [*TEST_BINARY_ARGV, "--message-format=json"], cwd=root, env=env, check=True, stdout=subprocess.PIPE, text=True
    )
    executable = None
    for line in completed.stdout.splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "polint"
            and "lib" in message["target"]["kind"]
            and message.get("executable")
            and message["profile"]["test"]
        ):
            executable = Path(message["executable"])
    if executable is None:
        raise SystemExit(f"could not find the polint lib-test binary in cargo's output for {root}")
    report.require_ignored_test(executable, report.DUMP_FILTER)
    return executable


def base_test_binary(commit: str) -> Path:
    """The dump binary of `commit`, built from a clean export of its tree.

    The export and its target directory live under this workspace's target
    directory, keyed by the commit, so a second comparison against the same
    base builds nothing, and no other checkout's build can replace the binary.
    """
    home = report.cargo_target_dir() / "js-bench-compare" / commit[:16]
    source = home / "src"
    if not (home / "exported").exists():
        shutil.rmtree(home, ignore_errors=True)
        source.mkdir(parents=True)
        archive = subprocess.Popen(["git", "archive", commit], cwd=bench.REPO_ROOT, stdout=subprocess.PIPE)
        subprocess.run(["tar", "-x", "-C", str(source)], stdin=archive.stdout, check=True)
        if archive.wait() != 0:
            raise SystemExit(f"git archive {commit} failed")
        (home / "exported").write_text(commit + "\n")
    return test_binary(source, home / "target")


def perf_wrapper(scratch: Path) -> bool:
    """Whether `perf stat` may count user instructions on this machine."""
    probe = scratch / "perf-probe"
    try:
        completed = subprocess.run(
            ["perf", "stat", "-x", ",", "-e", "instructions:u", "-o", str(probe), "--", "true"], capture_output=True
        )
    except FileNotFoundError:
        return False
    return completed.returncode == 0 and read_instructions(probe) is not None


def read_instructions(path: Path) -> int | None:
    """The instruction count of a `perf stat -x ,` output file."""
    if not path.exists():
        return None
    for line in path.read_text().splitlines():
        fields = line.split(",")
        if len(fields) > 2 and fields[2].startswith("instructions") and fields[0].isdigit():
            return int(fields[0])
    return None


# ---------------------------------------------------------------------------
# scoring one dump


def score(observed: dict, facts: report.Facts, sources: report.Sources) -> dict:
    """One package on one engine and plan: the counts behind every table cell.

    Recall is over the observed calls and callbacks, as in the report. Precision
    is the report's precision by tier at executed sites, over the union of a
    view's tiers: of the targets the view claims at a site the run called from,
    in an instrumented file, the share the run called there. `edges` maps each
    observed edge to the views that find it, so two engines compare edge by
    edge.
    """
    instrumented = set(observed["instrumented_files"])
    edges: dict[str, set[str]] = {}
    observed_at: dict[str, set[str]] = defaultdict(set)
    found = dict.fromkeys((view for view, _, _ in VIEWS), 0)
    total = 0
    for edge in observed["edges"]:
        if edge["kind"] == "implicit":
            continue
        total += 1
        site = facts.site_for(edge["site"])
        callee = facts.function_for(edge["callee"], edge["callee_name"])
        hits: set[str] = set()
        if site is not None and callee is not None:
            observed_at[site["key"]].add(callee["key"])
            if site["key"] in facts.complete_sites and callee["key"] in facts.claims(site["key"], "exact"):
                hits.add("exact_complete")
            for view, _, tiers in VIEWS:
                if any(callee["key"] in facts.claims(site["key"], tier) for tier in tiers):
                    hits.add(view)
                    found[view] += 1
        edges.setdefault(f"{edge['kind']} {edge['site']} -> {edge['callee']}", set()).update(hits)
    views = {}
    for view, _, tiers in VIEWS:
        claimed = called = 0
        for site_key, callees in observed_at.items():
            targets = set().union(*(facts.claims(site_key, tier) for tier in tiers))
            countable = [
                target
                for target in targets
                if (function := facts.functions.get(target)) is not None
                and not function["module"]
                and function["file"] in instrumented
            ]
            claimed += len(countable)
            called += sum(target in callees for target in countable)
        views[view] = {
            "found": found[view],
            "claimed": claimed,
            "called": called,
        }
    exact = report.tier_precision(observed, observed_at, facts, sources)["exact"]
    return {
        "observed_edges": total,
        "views": views,
        "edges": edges,
        "wrong_exact": [example for example in exact["examples"] if example["answer"] == "single_target"],
        "wrong_exact_count": exact["single_target"],
        "heuristic_edges": report.apart_edges(facts.dump, facts.plan),
    }


def pool(scores: list[dict]) -> dict:
    """The pooled counts of several packages: sums, never a mean of ratios."""
    pooled = {"observed_edges": sum(s["observed_edges"] for s in scores), "views": {}}
    for view, _, _ in VIEWS:
        pooled["views"][view] = {
            key: sum(s["views"][view][key] for s in scores) for key in ("found", "claimed", "called")
        }
    return pooled


def measures(scored: dict, view: str) -> dict:
    """Recall, precision and F1 of one view, as fractions or `None` where undefined."""
    counts = scored["views"][view]
    recall = fraction(counts["found"], scored["observed_edges"])
    precision = fraction(counts["called"], counts["claimed"])
    if recall is None or precision is None:
        f1 = None
    elif recall + precision == 0:
        f1 = 0.0
    else:
        f1 = 2 * precision * recall / (precision + recall)
    return {"recall": recall, "precision": precision, "f1": f1}


def fraction(hit: int, total: int) -> float | None:
    return None if total == 0 else hit / total


def lost_edges(base: dict, head: dict) -> list[dict]:
    """Observed edges a view finds on the base and not on the branch."""
    lost = []
    for edge, base_views in sorted(base["edges"].items()):
        gone = [view for view, _ in LOSS_VIEWS if view in base_views and view not in head["edges"].get(edge, set())]
        if gone:
            lost.append({"edge": edge, "views": gone})
    return lost


# ---------------------------------------------------------------------------
# rendering


def percent(value: float | None) -> str:
    return "n/a" if value is None else f"{value * 100:.1f}%"


def points(base: float | None, head: float | None) -> str:
    """The change in percentage points; a loss is bold, also one that rounds to 0.0."""
    if base is None or head is None:
        return "n/a" if base is None and head is None else ("new" if base is None else "**gone**")
    text = f"{(head - base) * 100:+.1f}"
    if head < base:
        return f"**{text.replace('+', '-')}**"
    return text.replace("-0.0", "+0.0")


def render_tier_table(title: str, plan_result: dict, add) -> None:
    add(f"### {title}")
    add("")
    add("| Package | Tier | Recall | ± | Precision | ± | F1 | ± |")
    add("|---|---|---|---|---|---|---|---|")
    for group in ("tune", "held_out"):
        rows = [(name, row) for name, row in plan_result["packages"].items() if row["group"] == group]
        rows.append((POOLED[group], plan_result["pooled"][group]))
        for name, row in rows:
            for view, label, _ in VIEWS:
                base, head = row["base"][view], row["head"][view]
                cells = [name, label]
                for measure in ("recall", "precision", "f1"):
                    cells += [percent(head[measure]), points(base[measure], head[measure])]
                add("| " + " | ".join(cells) + " |")
    add("")


def ratio_change(base: float | None, head: float | None) -> str:
    if not base or head is None:
        return "n/a"
    return f"{(head - base) / base * 100:+.1f}%"


def arrow(base: float | None, head: float | None, scale: float, digits: int) -> str:
    if base is None or head is None:
        return "n/a"
    return f"{base / scale:.{digits}f} → {head / scale:.{digits}f}"


def render_cost(result: dict, add) -> None:
    cost = result["cost"]
    if cost is None:
        return
    add("### Cost")
    add("")
    counted = "Instructions ±" if cost["instructions"] else "CPU s (main → branch)"
    add(f"| Package | Plan | {counted} | Wall s (main → branch) | Peak RSS MB (main → branch) |")
    add("|---|---|---|---|---|")
    for row in cost["rows"]:
        base, head = row["base"], row["head"]
        if cost["instructions"]:
            work = ratio_change(base["instructions"], head["instructions"])
        else:
            work = f"{arrow(base['cpu_ms'], head['cpu_ms'], 1000, 2)} ({ratio_change(base['cpu_ms'], head['cpu_ms'])})"
        add(
            f"| {row['package']} | {PLAN_TITLES[row['plan']].lower()} | {work} "
            f"| {arrow(base['wall_ms'], head['wall_ms'], 1000, 2)} "
            f"| {arrow(base['peak_rss_bytes'], head['peak_rss_bytes'], 1_000_000, 0)} |"
        )
    add("")
    what = (
        "user instructions from `perf stat`"
        if cost["instructions"]
        else "`perf` may not count instructions on this machine, so the work column is CPU seconds (user plus system)"
    )
    add(
        f"One fact dump per package and plan, median of {cost['runs']} runs, the two engines run in turn; {what}. "
        f"Load average at the start {report.load_line(cost['load_start'])}, at the end "
        f"{report.load_line(cost['load_end'])}; "
        "wall time moves with the machine's load."
    )
    add("")


def edge_text(edge: str, sources: report.Sources | None) -> str:
    kind, _, rest = edge.partition(" ")
    site, _, callee = rest.partition(" -> ")
    if sources is None:
        return f"{kind} `{site}` → `{callee}`"
    return f"{kind} `{sources.at(site)}` `{report.cell(sources.excerpt(site, 60))}` → `{sources.at(callee)}`"


def render(result: dict, sources: dict | None = None) -> str:
    lines: list[str] = []
    add = lines.append
    head = result["head"]["commit"][:12] + (" with uncommitted changes" if result["head"]["dirty"] else "")
    add(f"## JS/TS call graph: `{head}` against `{result['base']['commit'][:12]}`")
    add("")
    for plan, plan_result in result["plans"].items():
        render_tier_table(PLAN_TITLES[plan], plan_result, add)
    add(
        "Values are % of the observed calls (recall) and of the claimed targets at executed sites (precision); "
        "± is percentage points against the base, bold for a loss. Precision is a lower bound: a run takes some "
        "paths only, so a target it did not call may still be a real one. F1 = 2PR / (P + R)."
    )
    add("")
    render_cost(result, add)

    wrong = [(plan, name, row) for plan, r in result["plans"].items() for name, row in r["packages"].items()]
    base_wrong = sum(row["wrong_exact"]["base"] for _, _, row in wrong)
    head_wrong = sum(row["wrong_exact"]["head"] for _, _, row in wrong)
    add(f"- Wrong exact targets: {head_wrong} (main {base_wrong}).")
    for plan, name, row in wrong:
        for example in row["wrong_exact"]["examples"]:
            add(
                f"  - {name}, {PLAN_TITLES[plan].lower()}: `{example['site']}` `{report.cell(example['site_text'])}` "
                f"claims {report.cell(example['target'])}"
            )
    lost = [
        (plan, name, edge)
        for plan, r in result["plans"].items()
        for name, row in r["packages"].items()
        for edge in row["lost"]
    ]
    labels = dict(LOSS_VIEWS)
    if not lost:
        add("- Edges lost against main: 0 (no observed edge left exact-complete, exact, exact + conservative or all).")
    else:
        by_view = {view: sum(1 for _, _, edge in lost if view in edge["views"]) for view, _ in LOSS_VIEWS}
        counts = ", ".join(f"{labels[view]} {count}" for view, count in by_view.items() if count)
        add(f"- Edges lost against main: {len(lost)} ({counts}).")
        for plan, name, edge in lost[:LOST_EDGES_LISTED]:
            left = ", ".join(labels[view] for view in edge["views"])
            add(
                f"  - {name}, {PLAN_TITLES[plan].lower()}: {edge_text(edge['edge'], (sources or {}).get(name))} "
                f"left {left}"
            )
        if len(lost) > LOST_EDGES_LISTED:
            add(f"  - … and {len(lost) - LOST_EDGES_LISTED} more, all in `compare.json`.")
    for plan, plan_result in result["plans"].items():
        parts = []
        for group, label in (("tune", "tune"), ("held_out", "held-out")):
            rows = [row for row in plan_result["packages"].values() if row["group"] == group]
            before = sum(row["heuristic_edges"]["base"] for row in rows)
            after = sum(row["heuristic_edges"]["head"] for row in rows)
            parts.append(f"{label} {before:,} → {after:,}")
        add(f"- Heuristic edges, {PLAN_TITLES[plan].lower()} (main → branch): {'; '.join(parts)}.")
    if result["failures"]:
        add("- Fact dumps that failed: " + "; ".join(result["failures"]) + ".")
    add("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# the run


def compare_scores(group: str, base: dict, head: dict) -> dict:
    """One package's row of a plan's result, from its two scores."""
    return {
        "group": group,
        "observed_edges": head["observed_edges"],
        "base": {view: measures(base, view) for view, _, _ in VIEWS},
        "head": {view: measures(head, view) for view, _, _ in VIEWS},
        "counts": {"base": base["views"], "head": head["views"]},
        "lost": lost_edges(base, head),
        "wrong_exact": {
            "base": base["wrong_exact_count"],
            "head": head["wrong_exact_count"],
            "examples": head["wrong_exact"],
        },
        "heuristic_edges": {"base": base["heuristic_edges"], "head": head["heuristic_edges"]},
    }


def plan_result(scores: dict, groups: dict) -> dict:
    """A plan's rows and pooled rows from `scores[package][side]`."""
    packages = {name: compare_scores(groups[name], sides["base"], sides["head"]) for name, sides in scores.items()}
    pooled = {}
    for group in POOLED:
        members = [sides for name, sides in scores.items() if groups[name] == group]
        base, head = pool([sides["base"] for sides in members]), pool([sides["head"] for sides in members])
        pooled[group] = {
            "observed_edges": head["observed_edges"],
            "base": {view: measures(base, view) for view, _, _ in VIEWS},
            "head": {view: measures(head, view) for view, _, _ in VIEWS},
            "counts": {"base": base["views"], "head": head["views"]},
        }
    return {"packages": packages, "pooled": pooled}


def median_cost(samples: list[dict]) -> dict:
    row = {}
    for key in ("wall_ms", "cpu_ms", "peak_rss_bytes", "instructions"):
        values = [sample[key] for sample in samples if sample.get(key) is not None]
        row[key] = statistics.median(values) if values else None
    return row


def run(args, *, inputs: dict | None = None, recordings: str = "packages") -> int:
    if inputs is None:
        inputs = bench.load_inputs()
    packages = bench.select_packages(inputs, args.only)
    typescript = report.find_typescript(args)
    plans = [NO_TYPES_PLAN]
    if args.refined:
        plans.append(REFINED_PLAN)
    if typescript is not None:
        report.PLANS[report.TYPED_PLAN] = report.PLANS["refined"]
        plans.append(report.TYPED_PLAN)
    base_commit = resolve_base(args.base)
    head_commit = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain", "--untracked-files=no"))
    print(f"building {base_commit[:12]} (base) and {head_commit[:12]} (branch)", file=sys.stderr)
    binaries = {"base": base_test_binary(base_commit), "head": test_binary(bench.REPO_ROOT, None)}
    groups = {package["name"]: "held_out" if package.get("held_out") else "tune" for package in packages}
    failures: list[str] = []

    with tempfile.TemporaryDirectory(prefix="polint-js-bench-compare-") as scratch_name:
        scratch = Path(scratch_name)
        _, trees = report.stage(scratch, {**inputs, "package": packages}, [])
        typed_trees = {}
        if typescript is not None:
            typed_trees = report.stage_typed(scratch, {name: tree for name, tree in trees.items()})
        instructions = perf_wrapper(scratch)
        load_start = [round(value, 2) for value in os.getloadavg()]
        (scratch / "dumps").mkdir()
        # Every dump runs before any is loaded: a child's peak RSS starts at
        # this process's resident size, so it stays small while it measures.
        dumps = {}
        samples = defaultdict(list)
        for name in trees:
            for plan in plans:
                tree = typed_trees[name] if plan == report.TYPED_PLAN else trees[name]
                for run_index in range(max(1, args.runs)):
                    for side, binary in binaries.items():
                        out = scratch / "dumps" / f"{name.replace('/', '__')}-{plan}-{side}.json"
                        counter = scratch / "perf.csv"
                        counter.unlink(missing_ok=True)
                        wrapper = (
                            ("perf", "stat", "-x", ",", "-e", "instructions:u", "-o", str(counter), "--")
                            if instructions
                            else ()
                        )
                        run_entry = report.run_dump(
                            binary,
                            tree,
                            plan,
                            out,
                            args.dump_timeout,
                            typescript if plan == report.TYPED_PLAN else None,
                            wrapper=wrapper,
                        )
                        run_entry["typed"] = plan == report.TYPED_PLAN
                        dumps[(name, plan, side)] = run_entry
                        if run_entry["error"]:
                            continue
                        samples[(name, plan, side)].append(
                            {**run_entry["cost"], "instructions": read_instructions(counter) if instructions else None}
                        )
            print(f"dumped {name}", file=sys.stderr)
        load_end = [round(value, 2) for value in os.getloadavg()]

        results = {}
        sources = {}
        for plan in plans:
            scores = {}
            for package in packages:
                name = package["name"]
                observed = json.loads((bench.OBSERVED / recordings / f"{name}.calls.json").read_text())
                sources[name] = report.Sources(bench.require_fetched(package))
                sides = {}
                for side in binaries:
                    run_entry = dumps[(name, plan, side)]
                    report.load_dump(run_entry)
                    if run_entry["dump"] is None:
                        failures.append(f"{name} {plan} {side}: {run_entry['error']}")
                        continue
                    sides[side] = score(observed, report.Facts(run_entry["dump"], plan), sources[name])
                    run_entry["dump"] = None
                if len(sides) == len(binaries):
                    scores[name] = sides
            results[plan] = plan_result(scores, groups)
        cost = None
        if not args.no_cost:
            cost = {
                "instructions": instructions,
                "runs": max(1, args.runs),
                "load_start": load_start,
                "load_end": load_end,
                "rows": [
                    {
                        "package": name,
                        "plan": plan,
                        "base": median_cost(samples[(name, plan, "base")]),
                        "head": median_cost(samples[(name, plan, "head")]),
                    }
                    for name in trees
                    for plan in plans
                    if samples[(name, plan, "base")] and samples[(name, plan, "head")]
                ],
            }
        result = {
            "schema": COMPARE_SCHEMA,
            "base": {"commit": base_commit},
            "head": {"commit": head_commit, "dirty": dirty},
            "typescript": report.typescript_version(typescript),
            "plans": results,
            "cost": cost,
            "failures": failures,
        }
        text = render(result, sources)

    out_dir = Path(args.out) if args.out else report.cargo_target_dir() / "js-bench-compare" / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "compare.json").write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    (out_dir / "compare.md").write_text(text)
    print(text)
    print(f"wrote {out_dir / 'compare.md'} and {out_dir / 'compare.json'}", file=sys.stderr)
    wrong = sum(row["wrong_exact"]["head"] for r in results.values() for row in r["packages"].values())
    if failures:
        print("fact dumps that failed:\n" + "\n".join(failures), file=sys.stderr)
    if wrong:
        print(f"the branch claims {wrong} wrong exact target(s)", file=sys.stderr)
    return 1 if failures or wrong else 0
