"""Public Vite/React app recordings and tier comparisons, or a private census."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

import app_census
import bench
import compare
import report

OBSERVED = bench.OBSERVED / "apps"


def fetch() -> dict:
    """The same application sources go to the analyser and the recorder."""
    manifest = tomllib.loads((bench.BENCH_DIR / "apps.toml").read_text())
    bench.PACKAGES_DIR.mkdir(parents=True, exist_ok=True)
    for app in manifest["app"]:
        app["name"] = app["repo"].split("/")[1]
        app["analysed"] = ["src/**/*.ts", "src/**/*.tsx"]
        app["exclude"] = ["src/setupTests.ts"]
        url = f"https://codeload.github.com/{app['repo']}/tar.gz/{app['version']}"
        bench.fetch_tarball(bench.package_dir(app), url, app["integrity"], app["sha256"],
                            prefix=f"{app['name']}-{app['version']}")
    return {**bench.load_inputs(), "package": manifest["app"]}


def combine(output: Path, node_version: str) -> dict:
    """Merge isolated test forks, rejecting incomplete or failed suites."""
    def read(path: Path) -> dict:
        if path.is_symlink() or not path.is_file():
            raise SystemExit("Missing or invalid Vitest output")
        return json.loads(path.read_text())

    summary = read(output / "tests.json")
    runs = [read(path) for path in output.glob("[0-9]*.json")]
    if not summary["success"] or not summary["numPassedTests"] or not runs:
        raise SystemExit("Vitest failed or did not run any tests")
    if sorted(run["suite"] for run in runs) != sorted(r["name"] for r in summary["testResults"]):
        raise SystemExit("Missing Vitest worker recording")
    for run in runs:
        if (run["schema"] != "polint-js-bench-observed-calls-2" or run["node"] != node_version
                or run["failures"] or run["transformed_not_instrumented"]):
            raise SystemExit(f"Invalid Vitest recording for {run['suite']}")

    def unique(key: str) -> list:
        return sorted({value for run in runs for value in run[key]})

    def rows(key: str, *fields: str) -> list:
        indexed = {tuple(row[field] for field in fields): row for run in runs for row in run[key]}
        return [indexed[k] for k in sorted(indexed)]

    edges = rows("edges", "kind", "site", "callee")
    if not any(edge["kind"] in ("call", "callback") for edge in edges):
        raise SystemExit("No in-app calls recorded")
    return {
        "schema": runs[0]["schema"],
        "node": node_version,
        "passed_tests": summary["numPassedTests"],
        "instrumented_files": unique("instrumented_files"),
        "instrumented_functions": len(unique("functions")),
        "transformed_not_instrumented": [],
        "failures": [],
        "entered_functions": rows("entered_functions", "function"),
        "edges": edges,
    }


def record_once(inputs: dict, app: dict, modules: Path) -> dict:
    files, _ = bench.package_files(app)
    with tempfile.TemporaryDirectory(prefix="polint-app-output-") as scratch:
        os.chmod(scratch, 0o777)
        argv = [
            *bench.sandbox_flags(tmp_size="512m"),
            "-e", "BENCH_ROOT=/tmp/app", "-e", "BENCH_MODE=vitest", "-e", "BENCH_OUT=/out",
            "-e", f"BENCH_FILES={json.dumps(files)}",
            "-v", f"{bench.require_fetched(app)}:/input:ro",
            "-v", f"{modules}:/modules:ro", "-v", f"{bench.recorder_tool(inputs, 'parser')}:/parser:ro",
            "-v", f"{bench.OBSERVED}:/bench/observed:ro", "-v", f"{bench.RECORDER}:/recorder:ro",
            "-v", f"{scratch}:/out",
            inputs["sandbox"]["image"], "node", "/bench/observed/apps/vitest.mjs",
        ]
        bench.run_container(argv, bench.RECORD_TIMEOUT_S, check=True)
        observed = combine(Path(scratch), inputs["sandbox"]["node_version"])
        return {"source_sha256": app["sha256"], **observed}


def record(inputs: dict) -> int:
    for app in inputs["package"]:
        with tempfile.TemporaryDirectory(prefix="polint-app-install-") as scratch:
            modules = Path(scratch)
            for name in ("package.json", "package-lock.json"):
                shutil.copyfile(bench.require_fetched(app) / name, modules / name)
            bench.npm_in_container(inputs, modules, ["ci", "--no-audit", "--no-fund"])
            first = record_once(inputs, app, modules)
            if first != record_once(inputs, app, modules):
                raise SystemExit(f"{app['name']}: two different recordings, refusing to write")
        (OBSERVED / f"{app['name']}.calls.json").write_text(json.dumps(first, indent=2) + "\n")
        print(f"{app['name']}: {first['passed_tests']} tests passed twice", file=sys.stderr)
    return 0


def run(args) -> int:
    if args.graph_only and not args.polint:
        raise SystemExit("--graph-only requires --polint PATH")
    if args.private:
        if not args.polint:
            raise SystemExit("Local checkouts require --polint PATH for a pooled census")
        # No fetch, Docker, tests or tracked output on the private path.
        try:
            totals = app_census.census(args.polint, args.private, graph_only=args.graph_only)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            raise SystemExit("App census failed. Source paths and command output withheld.") from None
        print(json.dumps(totals, sort_keys=True))
        return 0
    inputs = fetch()
    if args.record:
        return record(inputs)
    if args.polint:
        with tempfile.TemporaryDirectory(prefix="polint-app-census-") as scratch:
            _, trees = report.stage(Path(scratch), inputs, [])
            results = {name: app_census.census(args.polint, [tree], graph_only=args.graph_only)
                       for name, tree in trees.items()}
            print(json.dumps(results, indent=2, sort_keys=True))
        return 0
    for app in inputs["package"]:
        path = OBSERVED / f"{app['name']}.calls.json"
        if not path.is_file() or json.loads(path.read_text()).get("source_sha256") != app["sha256"]:
            raise SystemExit(f"{app['name']}: missing or stale app recording")
    args.out = args.out or report.cargo_target_dir() / "js-app-compare" / "out"
    return compare.run(args, inputs=inputs, recordings="apps")
