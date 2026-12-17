#!/usr/bin/env python3
"""Fetch pinned scale repos and regenerate the committed scale-corpus artifact.

Runs the env-gated Rust regenerator that measures LOC, peak RSS, and cold/warm
wall-clock for each suite listed in `tests/golden-corpus/inputs.toml`. Writes
`research/evaluation-harness/baselines/scale-corpus-run.json`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path


ARTIFACT_REL = "research/evaluation-harness/baselines/scale-corpus-run.json"
GOLDEN_CORPUS_INPUTS_REL = "tests/golden-corpus/inputs.toml"
GOLDEN_CORPUS_SCHEMA = "polint-golden-corpus-inputs-1"
ARTIFACT_SCHEMA = "polint-scale-corpus-run-0"
ARTIFACT_WORKLOAD = "isolated_perf_full_pipeline"
VALID_STATUSES = frozenset({"ok", "oom", "error", "skipped_after_failure"})
TEST_FILTER = "eval::bench::scale_corpus::tests::regenerate_scale_corpus_run"
LIBTEST_SUMMARY_RE = re.compile(
    r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured;",
    re.MULTILINE,
)


def repo_root_from_script() -> Path:
    return Path(__file__).resolve().parent.parent


def expected_suite_ids(root: Path) -> list[str]:
    inputs_path = root / GOLDEN_CORPUS_INPUTS_REL
    with inputs_path.open("rb") as fh:
        inputs = tomllib.load(fh)
    schema = inputs.get("schema_version")
    if schema != GOLDEN_CORPUS_SCHEMA:
        raise ValueError(
            f"unsupported golden-corpus schema in {inputs_path}: {schema!r} "
            f"(expected {GOLDEN_CORPUS_SCHEMA!r})"
        )
    manifests = inputs.get("scale_suite_manifests")
    if not isinstance(manifests, list) or not manifests:
        raise ValueError(f"{inputs_path}: missing non-empty scale_suite_manifests")
    suite_ids: list[str] = []
    for rel in manifests:
        if not isinstance(rel, str) or not rel:
            raise ValueError(f"{inputs_path}: invalid scale_suite_manifests entry {rel!r}")
        manifest_path = root / rel
        with manifest_path.open("rb") as fh:
            suite = tomllib.load(fh)
        suite_id = suite.get("id")
        if not isinstance(suite_id, str) or not suite_id:
            raise ValueError(f"{manifest_path}: missing suite id")
        suite_ids.append(suite_id)
    return suite_ids


def parse_listed_tests(output: str) -> list[str]:
    tests: list[str] = []
    for line in output.splitlines():
        stripped = line.strip()
        if stripped.endswith(": test"):
            tests.append(stripped[: -len(": test")])
    return tests


def parse_libtest_summaries(output: str) -> list[tuple[str, int, int, int, int]]:
    return [
        (
            match.group(1),
            int(match.group(2)),
            int(match.group(3)),
            int(match.group(4)),
            int(match.group(5)),
        )
        for match in LIBTEST_SUMMARY_RE.finditer(output)
    ]


def validate_artifact(artifact: Path, expected_suites: list[str]) -> None:
    if not artifact.is_file():
        raise ValueError(f"missing freshly written artifact: {artifact}")
    try:
        data = json.loads(artifact.read_text(encoding="utf-8"))
    except json.JSONDecodeError as err:
        raise ValueError(f"failed to parse artifact JSON {artifact}: {err}") from err
    if not isinstance(data, dict):
        raise ValueError(f"{artifact}: root JSON value must be an object")
    if data.get("schema_version") != ARTIFACT_SCHEMA:
        raise ValueError(
            f"{artifact}: unsupported schema_version {data.get('schema_version')!r} "
            f"(expected {ARTIFACT_SCHEMA!r})"
        )
    limits = data.get("limits")
    if (
        not isinstance(limits, dict)
        or limits.get("workload") != ARTIFACT_WORKLOAD
        or not isinstance(limits.get("note"), str)
        or not limits["note"]
    ):
        raise ValueError(f"{artifact}: invalid limits block: {limits!r}")
    repos = data.get("repos")
    if not isinstance(repos, list) or not repos:
        raise ValueError(f"{artifact}: repos must be a non-empty list")

    seen_suites: set[str] = set()
    for row in repos:
        if not isinstance(row, dict):
            raise ValueError(f"{artifact}: repo row must be an object")
        suite_id = row.get("suite_id")
        if not isinstance(suite_id, str) or not suite_id:
            raise ValueError(f"{artifact}: repo row missing suite_id")
        seen_suites.add(suite_id)
        status = row.get("status")
        if status not in VALID_STATUSES:
            raise ValueError(f"{artifact}: {suite_id}: invalid status {status!r}")
        loc = row.get("loc")
        if not isinstance(loc, int) or loc <= 0:
            raise ValueError(f"{artifact}: {suite_id}: loc must be a positive integer, got {loc!r}")
        source_commit = row.get("source_commit")
        if not isinstance(source_commit, str) or len(source_commit) != 40:
            raise ValueError(f"{artifact}: {suite_id}: source_commit must be a 40-char SHA")
        if status == "ok":
            peak_rss = row.get("peak_rss_bytes")
            cold_ms = row.get("cold_wall_clock_ms")
            if not isinstance(peak_rss, int) or peak_rss <= 0:
                raise ValueError(f"{artifact}: {suite_id}: ok row requires peak_rss_bytes > 0")
            if not isinstance(cold_ms, int) or cold_ms <= 0:
                raise ValueError(f"{artifact}: {suite_id}: ok row requires cold_wall_clock_ms > 0")
            if row.get("failure_detail") is not None:
                raise ValueError(f"{artifact}: {suite_id}: ok row must not carry failure_detail")
        else:
            detail = row.get("failure_detail")
            if not isinstance(detail, str) or not detail:
                raise ValueError(
                    f"{artifact}: {suite_id}: non-ok status {status!r} requires non-empty failure_detail"
                )

    missing = [suite_id for suite_id in expected_suites if suite_id not in seen_suites]
    if missing:
        raise ValueError(f"{artifact}: missing expected suite(s): {', '.join(missing)}")


def cargo_base_cmd(features: tuple[str, ...] = ("eval",)) -> list[str]:
    cmd = ["cargo", "test", "--release", "-p", "polint", "--lib"]
    if features:
        cmd.extend(["--features", ",".join(features)])
    cmd.append("--locked")
    return cmd


def run_scale_corpus(
    root: Path,
    *,
    skip_fetch: bool = False,
    test_filter: str = TEST_FILTER,
    features: tuple[str, ...] = ("eval",),
) -> int:
    try:
        expected_suites = expected_suite_ids(root)
    except (OSError, ValueError, tomllib.TOMLDecodeError) as err:
        print(f"invalid scale-corpus suite inventory: {err}", file=sys.stderr)
        return 1

    if not skip_fetch:
        fetch = subprocess.run(
            [sys.executable, str(root / "scripts/fetch-scale-repos.py"), "--repo-root", str(root)],
            cwd=root,
            check=False,
        )
        if fetch.returncode != 0:
            return fetch.returncode

    env = os.environ.copy()
    env["POLINT_WRITE_SCALE_CORPUS"] = "1"
    # Fail closed when a pin is absent: this target exists to publish numbers.
    env["POLINT_REQUIRE_BENCH_CORPUS"] = "1"

    base_cmd = cargo_base_cmd(features)

    # Confirm the exact env-gated regenerator is compiled into the selected release libtest
    # before executing anything; cargo exits 0 when a filter selects zero tests.
    list_cmd = [*base_cmd, "--", test_filter, "--exact", "--list"]
    print("verifying test selection:", " ".join(list_cmd), file=sys.stderr)
    listed_proc = subprocess.run(
        list_cmd,
        cwd=root,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if listed_proc.returncode != 0:
        if listed_proc.stderr:
            sys.stderr.write(listed_proc.stderr)
        if listed_proc.stdout:
            sys.stderr.write(listed_proc.stdout)
        return listed_proc.returncode

    listed_tests = parse_listed_tests(listed_proc.stdout)
    if listed_tests != [test_filter]:
        print(
            f"expected exact test {test_filter!r} in release libtest listing, "
            f"got {listed_tests!r} (ensure `--features eval` is enabled)",
            file=sys.stderr,
        )
        return 1

    # Remove any preexisting artifact before measuring so a stale JSON file on disk
    # can never satisfy post-run validation; restore it if the measurement fails.
    artifact = root / ARTIFACT_REL
    prior_artifact_bytes: bytes | None = None
    if artifact.is_file():
        prior_artifact_bytes = artifact.read_bytes()
        artifact.unlink()

    succeeded = False
    try:
        # Isolated child re-execs this same test binary; release keeps numbers realistic.
        # Filter + --exact belong after `--` so cargo does not treat them as its own flags.
        cmd = [*base_cmd, "--", test_filter, "--exact", "--nocapture"]
        print("running:", " ".join(cmd), file=sys.stderr)
        proc = subprocess.Popen(
            cmd,
            cwd=root,
            env=env,
            stdout=subprocess.PIPE,
            text=True,
        )
        stdout_lines: list[str] = []
        assert proc.stdout is not None
        for line in proc.stdout:
            sys.stdout.write(line)
            sys.stdout.flush()
            stdout_lines.append(line)
        proc.stdout.close()
        returncode = proc.wait()
        if returncode != 0:
            return returncode

        stdout_text = "".join(stdout_lines)
        summaries = parse_libtest_summaries(stdout_text)
        if (
            not re.search(rf"^test {re.escape(test_filter)} \.\.\.", stdout_text, flags=re.MULTILINE)
            or len(summaries) != 1
            or summaries[0][:4] != ("ok", 1, 0, 0)
        ):
            print(
                f"scale-corpus test did not prove 1 passed execution of {test_filter!r} "
                f"(summaries={summaries!r})",
                file=sys.stderr,
            )
            return 1

        try:
            validate_artifact(artifact, expected_suites)
        except ValueError as err:
            print(f"scale-corpus artifact check failed: {err}", file=sys.stderr)
            return 1

        succeeded = True
        print(f"ok wrote {artifact.relative_to(root)} ({len(expected_suites)} suites)", file=sys.stderr)
        return 0
    finally:
        if not succeeded and prior_artifact_bytes is not None:
            artifact.parent.mkdir(parents=True, exist_ok=True)
            artifact.write_bytes(prior_artifact_bytes)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=None,
        help="Repository root (defaults to parent of scripts/)",
    )
    parser.add_argument(
        "--skip-fetch",
        action="store_true",
        help="Do not run fetch-scale-repos.py first",
    )
    args = parser.parse_args()
    root = (args.repo_root or repo_root_from_script()).resolve()
    return run_scale_corpus(root, skip_fetch=args.skip_fetch)


if __name__ == "__main__":
    sys.exit(main())
