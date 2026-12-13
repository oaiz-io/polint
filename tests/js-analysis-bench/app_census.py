"""Measure the public SDK on isolated copies of local sources. Print totals only."""
import argparse
import json
import os
from pathlib import Path
import resource
import shutil
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
COUNTERS = ('calls', 'edges', 'external', 'symbols', 'exact_sites', 'package_exports')


def stage(source, root):
    if not source.is_dir():
        raise ValueError("missing source")
    for folder, dirs, files in os.walk(source):
        dirs[:] = [d for d in dirs if d not in {'node_modules', 'vendor', 'dist', 'target', '.git', '.polint'}]
        dest = root / Path(folder).relative_to(source)
        for name in files:
            path = Path(folder) / name
            if path.is_symlink() or not (path.suffix in {'.ts', '.js', '.jsx', '.tsx', '.mjs', '.cjs', '.mts', '.cts'}
                                         or name in {'tsconfig.json', 'package.json', 'jsconfig.json'}):
                continue
            dest.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, dest / name)


def setup(root):
    pack = root / '.polint/rules'
    (pack / 'src').mkdir(parents=True)
    shutil.copyfile(HERE / 'app_census.rs', pack / 'src/main.rs')
    sdk = json.dumps(str(HERE.parents[1] / 'crates/polint'))
    (pack / 'Cargo.toml').write_text(f'''[package]
name = "app-census"
version = "0.1.0"
edition = "2024"
publish = false
[dependencies]
polint = {{ path = {sdk}, default-features = false, features = ["sdk"] }}
[workspace]
''')
    (root / '.polint.toml').write_text('''[workspace]
include = ["**/*.{ts,tsx,js,jsx,mjs,cjs,mts,cts}"]
[rules]
paths = [".polint/rules"]
''')


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def check(polint, root, rule):
    run = subprocess.run([polint, 'check', '--format', 'json', '--only-rule', 'bench/' + rule,
                          '--fail-on', 'none', '--jobs', '4'], cwd=root, capture_output=True, check=True)
    rows = json.loads(run.stdout)['diagnostics']
    [message] = [row['message'] for row in rows if row['rule_id'] == 'bench/' + rule]
    return tuple(map(int, message.split()))


def census(polint: Path, paths: list[Path], *, graph_only=False) -> dict:
    polint = polint.resolve()
    totals = dict.fromkeys((*COUNTERS, 'cold_s', 'warm_s', 'cold_cpu_s', 'warm_cpu_s'), 0)
    if not graph_only:
        totals.update(flows_complete=0, no_program=0)
    for path in paths:
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            setup(root)
            # Build the thin rule host before timing analysis of the app.
            stub = root / 'stub.ts'
            stub.write_text('export function stub() {}')
            check(polint, root, 'app')
            stub.unlink()
            stage(path, root)
            for run in ('cold', 'warm'):
                start, before = time.monotonic(), cpu()
                counts = check(polint, root, 'app')
                totals[run + '_s'] += time.monotonic() - start
                totals[run + '_cpu_s'] += cpu() - before
                if run == 'cold':
                    cold = counts
                elif counts != cold:
                    raise ValueError('inconsistent census')
            for key, value in zip(COUNTERS, counts, strict=True):
                totals[key] += value
            if not graph_only:
                complete, missing = check(polint, root, 'flows')
                totals['flows_complete'] += complete
                totals['no_program'] += missing
    return totals


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--polint', required=True, type=Path)
    parser.add_argument('--graph-only', action='store_true')
    parser.add_argument('paths', type=Path, nargs='+')
    args = parser.parse_args()
    try:
        print(json.dumps(census(args.polint, args.paths, graph_only=args.graph_only), sort_keys=True))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError):
        raise SystemExit('App census failed. Source paths and command output withheld.') from None
