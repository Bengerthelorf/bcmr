#!/usr/bin/env python3
"""Measure verified downloads, compression, fast GET or dedup with an explicit SSH peer.

Example: python3 bench/network.py download my-test-host --mib 512 --workers 1 2 4 8
Uses the normal SSH trust policy and a private remote directory. Uploads can
populate the server's normal block cache. Use a dedicated test account.
"""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import statistics
import subprocess
import sys
import tempfile
import time


MIB = 1024**2
DEFAULT_BINARY = Path(__file__).resolve().parents[1] / "target/release/bcmr"


def host_alias(value):
    # No leading option, shell fragments, URI or embedded port. Let SSH config
    # choose credentials and endpoint for a single explicit alias.
    name = r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*"
    if not re.fullmatch(rf"(?:{name}@)?{name}", value):
        raise argparse.ArgumentTypeError("expected an SSH alias or user@alias")
    return value


def ssh(host, script):
    result = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ControlMaster=no", "-o", "ControlPath=none",
         "-o", "ConnectTimeout=10", host, script],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=300, check=True)
    return result.stdout.strip()


@contextmanager
def workspace(host):
    # The directory and token are generated locally. Never use a peer's
    # stdout, a previous benchmark path, or the account cache for cleanup.
    directory = "/tmp/bcmr-bench." + secrets.token_hex(16)
    token = secrets.token_hex(16)
    ssh(host, f"umask 077 && mkdir '{directory}' && cd '{directory}' && "
              f"printf %s '{token}' > .owner")
    prefix = (f"set -eu; test ! -L '{directory}'; cd -P '{directory}'; "
              f"test \"$(cat .owner)\" = '{token}'; ")
    try:
        yield directory, lambda command: ssh(host, prefix + command)
    finally:
        try:
            ssh(host, prefix + "rm -f ./src.bin ./dst.bin ./repeat.bin ./.owner; "
                              f"cd /; rmdir '{directory}'")
        except (OSError, subprocess.SubprocessError):
            print(f"Could not confirm cleanup of {host}:{directory}", file=sys.stderr)
            raise


def remote_digest(run, name):
    output = run(f"""if command -v sha256sum >/dev/null; then sha256sum < {name}
elif command -v shasum >/dev/null; then shasum -a 256 < {name}
else sha256 -q < {name}
fi""")
    fields = output.split()
    if not fields or not re.fullmatch(rb"[0-9a-fA-F]{64}", fields[0]):
        raise ValueError("expected a SHA-256 digest from the benchmark host")
    return fields[0].lower().decode("ascii")


def local_digest(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for data in iter(lambda: stream.read(MIB), b""):
            digest.update(data)
    return digest.hexdigest()


def generate(path, kind, mib):
    # Fresh bytes in every 1 MiB region prevent the 4 MiB block cache from
    # turning a compression comparison into a cache-hit benchmark.
    line = b"function collect(values) { return values.map(entry => entry.name); }\n"
    text = (line * (MIB // len(line) + 1))[:MIB]
    with path.open("wb") as stream:
        for _ in range(mib):
            noise = {"random": MIB, "mixed": MIB // 2, "text": 32}[kind]
            stream.write(os.urandom(noise))
            stream.write(text[noise:])


def measure(args, flags, source, destination):
    start = time.perf_counter()
    proc = subprocess.run(
        [args.binary, "copy", "--json", "--progress=off", *flags, source, destination],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=1800, check=True)
    elapsed = time.perf_counter() - start
    summary = json.loads(proc.stdout.splitlines()[-1])
    if (summary.get("type") != "result" or summary.get("status") != "success"
            or summary.get("bytes_done") != args.mib * MIB
            or ("-V" in flags and summary.get("verified") is not True)):
        raise ValueError("incomplete transfer or missing verification evidence")
    return dict(seconds=elapsed, backend=summary["backend"],
                fallback_reasons=summary.get("fallback_reasons", []),
                bytes_transferred=summary["bytes_transferred"],
                bytes_skipped=summary.get("bytes_skipped", 0))


def variants(args):
    if args.mode == "download":
        return {f"P{n}": ["--compress=none", "--direct=direct", "-V", "-P", str(n)]
                for n in args.workers}
    if args.mode == "fast":
        return {"default": ["--compress=none"], "fast": ["--compress=none", "--fast"]}
    if args.mode == "compress":
        return {name: [f"--compress={name}"] for name in ("none", "lz4", "zstd")}
    return {"first": ["--compress=none"], "repeat": ["--compress=none"]}


def benchmark(args):
    upload = args.mode in ("compress", "dedup")
    options = variants(args)
    samples = {name: [] for name in options}
    with tempfile.TemporaryDirectory(prefix="bcmr-network-") as tmp, workspace(args.host) as (directory, run):
        local = Path(tmp) / "data.bin"
        endpoint = f"{args.host}:{directory}"
        if not upload:
            run(f"dd if=/dev/urandom of=src.bin bs={MIB} count={args.mib} 2>/dev/null")
            expected = remote_digest(run, "src.bin")
        rounds = 1 if args.mode == "dedup" else args.rounds + 1
        for i in range(rounds):
            labels = list(options)
            rotate = i % len(labels)
            for label in labels[rotate:] + labels[:rotate]:
                if upload:
                    if label != "repeat":
                        generate(local, args.kind if args.mode == "compress" else "random", args.mib)
                    name = "repeat.bin" if label == "repeat" else "dst.bin"
                    row = measure(args, options[label], local, f"{endpoint}/{name}")
                    expected = remote_digest(run, name)
                    if args.mode == "compress" and row["bytes_skipped"]:
                        raise ValueError("cache hit invalidated the compression sample")
                else:
                    row = measure(args, options[label], f"{endpoint}/src.bin", local)
                if local.stat().st_size != args.mib * MIB or local_digest(local) != expected:
                    raise ValueError("benchmark result failed independent content validation")
                if upload and args.mode != "dedup":
                    run("rm -f ./dst.bin")
                elif not upload:
                    local.unlink()
                if i or args.mode == "dedup":
                    samples[label].append(row)
    for label, rows in samples.items():
        median = statistics.median(row["seconds"] for row in rows)
        print(json.dumps(dict(mode=args.mode, variant=label, mib=args.mib,
                              median_seconds=median, logical_mib_s=args.mib / median,
                              samples=rows, sha256_checked=True)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    for name, size in (("download", 256), ("fast", 1024), ("compress", 64), ("dedup", 64)):
        command = modes.add_parser(name)
        command.add_argument("host", type=host_alias)
        if name == "compress":
            command.add_argument("kind", nargs="?", choices=("text", "random", "mixed"), default="text")
        command.add_argument("binary", type=Path, nargs="?", default=os.environ.get("BCMR", DEFAULT_BINARY))
        command.add_argument("--mib", type=int, default=size)
        if name != "dedup":
            command.add_argument("--rounds", type=int, default=3)
        if name == "download":
            command.add_argument("--workers", type=int, nargs="+", default=[1, 2, 4, 8])
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if not args.binary.is_file() or not os.access(args.binary, os.X_OK):
        parser.error("supply an executable bcmr binary or build with cargo build --release --locked")
    if args.mib < 1 or getattr(args, "rounds", 1) < 1:
        parser.error("sizes and rounds must be positive")
    if any(not 1 <= n <= 128 for n in getattr(args, "workers", [])):
        parser.error("worker counts must be between 1 and 128")
    if args.mode == "dedup" and args.mib < 16:
        parser.error("dedup requires a file of at least 16 MiB")
    try:
        benchmark(args)
    except subprocess.CalledProcessError as exc:
        parser.exit(1, f"benchmark subprocess failed ({exc.returncode}) {exc.stderr[-1024:]!r} "
                       f"{exc.stdout[-1024:]!r}\n")
    except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
        parser.exit(1, f"benchmark failed {str(exc)!r}\n")


if __name__ == "__main__":
    main()
