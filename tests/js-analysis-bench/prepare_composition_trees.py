#!/usr/bin/env python3
"""Prepare pinned public JS/TS package trees for configured composition checks.

Materializes complete installs (without shipped-file pruning) into a disposable
output directory:

  - `<out>/axios`: unpacked from the pinned tarballs and dual content hashes in
    `inputs.toml` (`[[package]]` for axios + `[[tree]]` named `axios`).
  - `<out>/popular-public-packages`: installed from the committed lockfile in
    `popular-public-packages/` using `npm ci --ignore-scripts --no-audit --no-fund`.

Never executes analyzed package code or npm lifecycle scripts.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(BENCH_DIR))
import bench  # noqa: E402


def verify_and_extract_tarball(
    *,
    label: str,
    origin: str,
    integrity: str,
    expected_sha256: str,
    cache_path: Path,
    dest: Path,
) -> None:
    """Download `origin` if needed, verify sha256 + SRI integrity, and unpack `package/` into `dest`."""
    data: bytes | None = None
    if cache_path.is_file():
        candidate = cache_path.read_bytes()
        if hashlib.sha256(candidate).hexdigest() == expected_sha256:
            data = candidate

    if data is None:
        print(f"downloading {origin}", file=sys.stderr)
        with urllib.request.urlopen(origin, timeout=120) as response:
            data = response.read()
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        cache_path.write_bytes(data)

    actual_sha256 = hashlib.sha256(data).hexdigest()
    algorithm, _, expected_sri = integrity.partition("-")
    actual_sri = base64.b64encode(hashlib.new(algorithm, data).digest()).decode()
    if actual_sha256 != expected_sha256 or actual_sri != expected_sri:
        if cache_path.exists():
            cache_path.unlink()
        raise SystemExit(f"{label}: content hash mismatch; refusing to unpack")

    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)

    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        members = []
        for member in archive.getmembers():
            head, _, rest = member.name.partition("/")
            if head != "package" or not rest:
                continue
            member.name = rest
            members.append(member)
        archive.extractall(dest, members=members, filter="data")


def prepare_axios(out_dir: Path, tarball_cache: Path) -> Path:
    inputs = bench.load_inputs()
    pkg = next(p for p in inputs["package"] if p["name"] == "axios")
    tree = next(t for t in inputs["tree"] if t["name"] == "axios")

    axios_root = out_dir / "axios"
    if axios_root.exists():
        shutil.rmtree(axios_root)
    axios_root.mkdir(parents=True)

    root_cache = bench.PACKAGES_DIR / f"axios-{pkg['version']}.tgz"
    if not root_cache.is_file():
        root_cache = tarball_cache / f"axios-{pkg['version']}.tgz"
    verify_and_extract_tarball(
        label=f"axios-{pkg['version']}",
        origin=pkg["origin"],
        integrity=pkg["integrity"],
        expected_sha256=pkg["sha256"],
        cache_path=root_cache,
        dest=axios_root,
    )

    for module in tree["module"]:
        mod_name = bench.module_name(module)
        safe_name = mod_name.replace("/", "__")
        existing = bench.PACKAGES_DIR / f"module-{safe_name}-{module['version']}.tgz"
        mod_cache = existing if existing.is_file() else tarball_cache / f"module-{safe_name}-{module['version']}.tgz"
        verify_and_extract_tarball(
            label=f"{mod_name}@{module['version']}",
            origin=module["origin"],
            integrity=module["integrity"],
            expected_sha256=module["sha256"],
            cache_path=mod_cache,
            dest=axios_root / module["path"],
        )

    return axios_root


def prepare_popular(out_dir: Path) -> Path:
    fixture_dir = BENCH_DIR / "popular-public-packages"
    popular_root = out_dir / "popular-public-packages"
    if popular_root.exists():
        shutil.rmtree(popular_root)
    popular_root.mkdir(parents=True)

    for name in ("package.json", "package-lock.json", "main.js"):
        src = fixture_dir / name
        if not src.is_file():
            raise SystemExit(f"missing fixture file: {src}")
        shutil.copyfile(src, popular_root / name)

    npm_cache = out_dir / ".npm-cache"
    npm_cache.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "npm",
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--cache",
            str(npm_cache),
        ],
        cwd=popular_root,
        stdout=sys.stderr,
        check=True,
    )
    return popular_root


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--out",
        required=True,
        type=Path,
        help="Disposable directory where `axios` and `popular-public-packages` will be prepared.",
    )
    args = parser.parse_args()
    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    tarball_cache = out_dir / ".tarballs"

    axios_root = prepare_axios(out_dir, tarball_cache)
    popular_root = prepare_popular(out_dir)

    print(f"POLINT_COMPOSITION_AXIOS_ROOT={axios_root}")
    print(f"POLINT_COMPOSITION_POPULAR_ROOT={popular_root}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
