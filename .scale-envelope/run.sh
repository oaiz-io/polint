#!/usr/bin/env bash
# Timed, exclusive excalidraw full-pipeline measurement.
# usage: run.sh <label> [capabilities-csv]
set -uo pipefail
REPO_ROOT="${POLINT_SCALE_ENVELOPE_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cd "$REPO_ROOT" || exit 2
LABEL="${1:?label}"
CAPS="${2:-}"
REPO="${POLINT_SCALE_ENVELOPE_REPO:-research/evaluation-harness/repos/excalidraw-excalidraw}"
OUT="${POLINT_SCALE_ENVELOPE_OUT:-.scale-envelope/runs}"
TEST_NAME="eval::bench::runner::tests::perf_child_measure_entry"
mkdir -p "$OUT"

# Select the Cargo-reported release libtest binary with the `eval` feature enabled.
BIN="${POLINT_TEST_BIN:-}"
if [ -z "$BIN" ]; then
  BIN="$(
    cargo test --release -p polint --lib --features eval --locked --no-run --message-format=json-render-diagnostics \
      | python3 -c '
import json, sys
exe = None
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if (
        msg.get("reason") == "compiler-artifact"
        and msg.get("target", {}).get("name") == "polint"
        and "lib" in msg.get("target", {}).get("kind", [])
        and msg.get("profile", {}).get("test")
        and msg.get("executable")
    ):
        exe = msg["executable"]
if not exe:
    sys.exit(1)
print(exe)
'
  )" || { echo "failed to resolve release polint libtest binary with --features eval" >&2; exit 2; }
fi

if [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
  echo "libtest binary is missing or not executable: $BIN" >&2
  exit 2
fi

# Validate even an explicit POLINT_TEST_BIN via exact test listing so neither a
# non-eval libtest binary nor an unrelated executable accepting --list can pass.
LIST_OUT="$("$BIN" --exact "$TEST_NAME" --list 2>&1)"
LIST_RC=$?
if [ "$LIST_RC" -ne 0 ]; then
  echo "failed to list exact test $TEST_NAME from $BIN (exit $LIST_RC)" >&2
  printf '%s\n' "$LIST_OUT" >&2
  exit 2
fi
python3 - "$TEST_NAME" "$LIST_OUT" <<'PY' || exit 2
import sys

expected = sys.argv[1]
lines = [line.strip() for line in sys.argv[2].splitlines() if line.strip()]
tests = [line[: -len(": test")] for line in lines if line.endswith(": test")]
if tests != [expected] or "1 test, 0 benchmarks" not in lines:
    print(
        f"binary does not expose exact libtest entry {expected!r} "
        f"(found {tests!r}; build with --features eval)",
        file=sys.stderr,
    )
    sys.exit(1)
PY

MTIME="$(python3 -c 'import datetime, os, sys; print(datetime.datetime.fromtimestamp(os.stat(sys.argv[1]).st_mtime, datetime.timezone.utc).isoformat())' "$BIN")"
echo "binary: $BIN ($MTIME)"

# Never time on a busy box, and never time a run that inherits a poisoned cache.
if [ -r /proc/loadavg ]; then
  LOAD=$(awk '{print $1}' /proc/loadavg)
else
  LOAD=$(python3 -c 'import os; print(f"{os.getloadavg()[0]:.2f}")')
fi
echo "loadavg: $LOAD"
rm -rf "$REPO/.polint/cache"

# Clear prior outputs for this label so a stale measurement sentinel cannot pass.
rm -f "$OUT/$LABEL.stdout" "$OUT/$LABEL.stderr" "$OUT/$LABEL.timeline.json"

ENVS=(POLINT_PERF_CHILD_REPO="$REPO" RUST_LOG="${RUST_LOG:-polint::kernel::stage=info}")
if [ -n "${EXTRA_ENV:-}" ]; then for kv in $EXTRA_ENV; do ENVS+=("$kv"); done; fi
if [ -n "$CAPS" ]; then ENVS+=(POLINT_PERF_CHILD_CAPABILITIES="$CAPS"); fi
if [ -n "${COLD_ONLY:-}" ]; then ENVS+=(POLINT_PERF_CHILD_COLD_ONLY=1); fi

env "${ENVS[@]}" \
  python3 .scale-envelope/rssrun.py --label "$LABEL" \
    --timeline "$OUT/$LABEL.timeline.json" \
    --as-limit-gb "${AS_LIMIT_GB:-11}" --timeout "${TIMEOUT:-2400}" \
    -- "$BIN" --exact "$TEST_NAME" \
       --nocapture --test-threads=1 \
  > "$OUT/$LABEL.stdout" 2> "$OUT/$LABEL.stderr"
RC=$?
echo "exit=$RC"
tail -2 "$OUT/$LABEL.stderr"
if [ "$RC" -ne 0 ]; then
  echo "measurement process failed with exit=$RC" >&2
  exit "$RC"
fi

python3 - "$OUT/$LABEL.stdout" <<'PY' || exit 1
import json
import re
import sys
from pathlib import Path

stdout_path = Path(sys.argv[1])
if not stdout_path.is_file():
    print(f"missing fresh measurement stdout: {stdout_path}", file=sys.stderr)
    sys.exit(1)

text = stdout_path.read_text(encoding="utf-8", errors="replace")
matches = re.findall(
    r"<<<POLINT_PERF_POINT_BEGIN>>>(.*?)<<<POLINT_PERF_POINT_END>>>",
    text,
    flags=re.DOTALL,
)
if len(matches) != 1:
    print(
        f"expected 1 fresh measurement sentinel in {stdout_path}, found {len(matches)}",
        file=sys.stderr,
    )
    sys.exit(1)

try:
    point = json.loads(matches[0])
except json.JSONDecodeError as err:
    print(f"unparseable measurement sentinel JSON in {stdout_path}: {err}", file=sys.stderr)
    sys.exit(1)

if not isinstance(point, dict):
    print(f"measurement sentinel in {stdout_path} must be a JSON object", file=sys.stderr)
    sys.exit(1)

required = ("repo_id", "repo_file_count", "cold_wall_clock_ms", "peak_rss_bytes")
missing = [key for key in required if key not in point]
if missing:
    print(
        f"measurement sentinel in {stdout_path} missing required field(s): {', '.join(missing)}",
        file=sys.stderr,
    )
    sys.exit(1)

if not isinstance(point["peak_rss_bytes"], int) or point["peak_rss_bytes"] <= 0:
    print(
        f"measurement sentinel in {stdout_path} has non-positive peak_rss_bytes: "
        f"{point['peak_rss_bytes']!r}",
        file=sys.stderr,
    )
    sys.exit(1)

formatted = json.dumps(point, indent=4).splitlines()
print("\n".join(formatted[:30]))
PY
