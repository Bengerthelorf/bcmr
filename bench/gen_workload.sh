#!/usr/bin/env bash
# Usage: gen_workload.sh <new_directory> <kind>
# Use a single process even for the 100,000-file case.
set -eu
exec python3 - "$@" <<'PY'
import argparse
import os
from pathlib import Path

parser = argparse.ArgumentParser(prog="gen_workload.sh")
parser.add_argument("out", type=Path, help="a new directory, never an existing tree")
parser.add_argument("kind", choices=("many-small", "many-medium", "single-large", "codebase-like"))
args = parser.parse_args()
out = args.out
try:
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
except OSError as exc:
    parser.error(f"cannot create a fresh workload directory ({exc})")

count = total = 0


def put(path, size):
    global count, total
    with path.open("xb") as stream:
        for offset in range(0, size, 1024 * 1024):
            stream.write(os.urandom(min(size - offset, 1024 * 1024)))
    count += 1
    total += size


if args.kind in ("many-small", "many-medium"):
    files, size = (1000, 1024) if args.kind == "many-small" else (100, 65536)
    for i in range(1, 101):
        folder = out / f"d{i}"
        folder.mkdir()
        for j in range(1, files + 1):
            put(folder / f"f{j}.bin", size)
elif args.kind == "single-large":
    put(out / "big.bin", 2 * 1024**3)
else:
    for i in range(1, 51):
        pkg = out / f"pkg{i}"
        for sub in ("src", "lib", "test"):
            (pkg / sub).mkdir(parents=True)
        for j in range(1, 21):
            put(pkg / "src" / f"mod{j}.js", 4096)
            put(pkg / "test" / f"spec{j}.js", 2048)
        put(pkg / "package.json", 8192)
        put(pkg / "lib/index.js", 16384)
        (pkg / "linked.js").symlink_to(f"../pkg{i % 50 + 1}/lib/index.js")
print(f"workload={args.kind} files={count} bytes={total}")
PY
