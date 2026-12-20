#!/usr/bin/env python3
"""Compare local, loopback and delayed OpenSSH SFTP operations in a private fixture.

Example: python3 bench/compare_transfer.py /path/to/bcmr-before target/release/bcmr
Each SFTP reply is available after a fixed delay. Queued replies age together,
so a window pays substantially less waiting time than stop-and-wait. This
models latency only. Optional direct and direct-verify cases transfer through
real encrypted IPv4 loopback sockets. The local driver replaces the SSH bootstrap
for these cases. No case measures physical network speed or SSH encryption.
"""
import argparse
import filecmp
import json
import math
import os
from pathlib import Path
import queue
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time


DIRECT_CASES = ("direct", "direct-verify")
MOVE_CASES = ("move-tree", "move-tree-force")


def local_bootstrap():
    # No sshd, credentials or network login. Accept only requests for our
    # fixture, execute the tested binary on both ends, and force loopback.
    args = sys.argv[2:]
    while args[:1] == ["-o"]:
        args = args[2:]
    if args[:1] != ["bench"] or len(args) < 2:
        raise SystemExit("expected a benchmark command for bench")
    remote = os.environ["BENCH_REMOTE"]
    executable = os.environ["BENCH_BCMR"]
    os.chdir(remote)
    os.environ.update(HOME=remote, SSH_CONNECTION="127.0.0.1 12345 127.0.0.1 22")
    if args[1:3] == ["bcmr", "serve"]:
        os.execv(executable, [executable, "serve", "--root", remote])
    os.execv("/bin/sh", ["sh", "-c", " ".join(args[1:])])


def subsystem():
    if os.environ.get("BENCH_DIRECT") == "1":
        local_bootstrap()
    if "-s" not in sys.argv or sys.argv[-1] != "sftp" or "bench" not in sys.argv:
        raise SystemExit("benchmark accepts only the local SFTP subsystem")
    delay = float(os.environ["BENCH_DELAY"]) / 1000
    server = subprocess.Popen([os.environ["BENCH_SERVER"]], cwd=os.environ["BENCH_REMOTE"],
                              stdin=sys.stdin.buffer, stdout=subprocess.PIPE)
    pending = queue.Queue(maxsize=128)

    def receive():
        try:
            while True:
                header = server.stdout.read(4)
                if len(header) != 4:
                    return
                length = int.from_bytes(header, "big")
                if not 0 < length <= 1024 * 1024:
                    return
                data = server.stdout.read(length)
                if len(data) != length:
                    return
                pending.put((time.monotonic() + delay, header + data))
        finally:
            pending.put(None)

    threading.Thread(target=receive, daemon=True).start()
    try:
        while (item := pending.get()) is not None:
            deadline, frame = item
            left = deadline - time.monotonic()
            if left > 0:
                time.sleep(left)
            sys.stdout.buffer.write(frame)
            sys.stdout.buffer.flush()
    finally:
        server.terminate()
        server.wait()


def loopback_env(root, server=None, delay_ms=0):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("BCMR_", "SSH_", "BENCH_"))}
    remote = root / "remote"
    remote.mkdir()
    ssh = root / "ssh"
    ssh.write_text("#!/bin/sh\nexec " + shlex.join([sys.executable, str(Path(__file__).resolve()),
                                                 "--subsystem"]) + ' "$@"\n')
    ssh.chmod(0o700)
    env.update(PATH=str(root) + os.pathsep + env["PATH"], HOME=str(root),
               XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
               XDG_CACHE_HOME=str(root / "cache"), BCMR_JOBS_DIR=str(root / "jobs"),
               BCMR_SSH_NO_MULTIPLEX="1", BENCH_SERVER=server or "", BENCH_REMOTE=str(remote),
               BCMR_CAS_DIR=str(root / "cas"), BENCH_DELAY=str(delay_ms), TERM="dumb")
    return env, remote


def compare(args, root):
    server = next((p for p in ("/usr/libexec/sftp-server", "/usr/lib/openssh/sftp-server",
                               "/usr/lib/ssh/sftp-server", "/opt/homebrew/libexec/sftp-server",
                               shutil.which("sftp-server"))
                   if p and Path(p).is_file() and os.access(p, os.X_OK)), None)
    env, remote = loopback_env(root, server, args.delay_ms)
    dense = root / "dense"
    mib = 1024 * 1024
    sparse = root / "sparse"
    if any(case in ("dense", "dense-verify", *DIRECT_CASES) for case in args.cases):
        # Different data at each offset exposes an out-of-order stripe.
        with dense.open("wb") as stream:
            for _ in range(args.local_mib):
                stream.write(os.urandom(mib))
    if "sparse" in args.cases:
        with sparse.open("wb") as stream:
            for offset in range(0, args.local_mib, args.sparse_stride_mib):
                stream.seek(offset * mib)
                stream.write(os.urandom(mib))
            stream.truncate(args.local_mib * mib)
    if any(case in DIRECT_CASES for case in args.cases):
        os.link(dense, remote / "dense")
    sample = os.urandom(args.sftp_mib * 1024 * 1024 + 257)
    (root / "sample").write_bytes(sample)
    (remote / "sample").write_bytes(sample)
    for base in ["src", "mirror/src"]:
        path = root / base
        path.mkdir(parents=True)
        for n in range(args.files):
            leaf = path / str(n)
            leaf.write_bytes(str(n).encode() * 100)
            stamp = 1000 if base == "src" else 2000
            os.utime(leaf, (stamp, stamp))
    if any(case in MOVE_CASES for case in args.cases):
        reference = root / "mirror/src"
        names = {entry.name for entry in reference.iterdir()}
        logical = sum((reference / name).stat().st_size for name in names)

    def invoke(binary, case, requests, parallel=4):
        common = ["copy", "--progress=off"]
        destination = None
        if case in ("dense", "dense-verify", "sparse"):
            source = sparse if case == "sparse" else dense
            destination = root / "local-copy"
            command = common + ["--reflink=disable", "--sparse=auto"]
            if case == "dense-verify":
                command.append("-V")
            command.extend([str(source), str(destination)])
        elif case == "check":
            command = ["check", "--json", "-r", "src", "mirror"]
        elif case == "small":
            source = root / "src"
            destination = root / "tree"
            command = common + ["-r", "--reflink=disable", str(source), str(destination)]
        elif case in MOVE_CASES:
            source = root / "src"
            destination = root / "renamed"
            identity = source.stat()
            flags = "-rfy" if case == "move-tree-force" else "-r"
            command = ["move", "--json", flags, str(source), str(destination)]
        elif case == "startup":
            command = ["--version"]
        elif case in DIRECT_CASES:
            source = remote / "dense"
            destination = root / "result"
            command = common + ["--json", "--direct=direct", "--compress=none", "-P", str(parallel)]
            if case == "direct-verify":
                command.append("-V")
            command.extend(["bench:dense", "result"])
        else:
            upload = case == "upload"
            source = root / "sample" if upload else remote / "sample"
            destination = remote / "result" if upload else root / "result"
            command = common + ["--remote-backend=sftp", "-V"] + (
                ["sample", "bench:result"] if upload else ["bench:sample", "result"])
        settings = dict(env, BCMR_SFTP_REQUESTS=str(requests),
                        BENCH_DIRECT=str(int(case in DIRECT_CASES)), BENCH_BCMR=str(binary))
        repeat = 20 if case == "startup" else 1
        start = time.perf_counter()
        for _ in range(repeat):
            out = subprocess.run([binary, *command], cwd=root, capture_output=True,
                                 timeout=240, env=settings)
            if out.returncode:
                raise RuntimeError((case, str(binary), out.stdout[-1000:], out.stderr[-1000:]))
        seconds = (time.perf_counter() - start) / repeat
        if case in DIRECT_CASES:
            summary = json.loads(out.stdout.splitlines()[-1])
            # Older builds do not report the backend. Reject an observed
            # fallback instead of crediting the result to the direct link.
            assert summary.get("backend", "direct") == "direct", summary
            assert not summary.get("fallback_reasons"), summary
            if case == "direct-verify" and "schema_version" in summary:
                assert summary["verified"], summary
        if case == "check":
            report = json.loads(out.stdout)
            assert report["in_sync"]
            if "hashed_files" in report["summary"]:
                assert report["summary"]["hashed_files"] == args.files
        elif case == "startup":
            assert b"bcmr " in out.stdout
        elif case == "small":
            assert sorted(p.name for p in source.iterdir()) == sorted(p.name for p in destination.iterdir())
            assert all((destination / p.name).read_bytes() == p.read_bytes() for p in source.iterdir())
            shutil.rmtree(destination)
        elif case in MOVE_CASES:
            summary = json.loads(out.stdout.splitlines()[-1])
            assert summary["status"] == "success" and not source.exists(), summary
            assert summary["bytes_transferred"] == 0 and summary["bytes_renamed"] == logical, summary
            assert os.path.samestat(identity, destination.stat())
            assert {entry.name for entry in destination.iterdir()} == names
            assert all((destination / name).read_bytes() == (reference / name).read_bytes() for name in names)
            destination.rename(source)
        elif destination:
            filecmp.clear_cache()
            assert filecmp.cmp(source, destination, shallow=False)
            destination.unlink()
        return seconds

    for case in args.cases:
        if case in ("upload", "download") and not server:
            print(f"skipping {case} (sftp-server unavailable)", file=sys.stderr, flush=True)
            continue
        variants = {"before": (args.before.resolve(), 32), "after": (args.after.resolve(), 32)}
        if case in ("upload", "download"):
            variants["serial"] = (args.after.resolve(), 1)
        if case in DIRECT_CASES:
            variants["single"] = (args.after.resolve(), 32)
        runs = {key: [] for key in variants}
        for i in range(args.rounds + 1):
            order = list(variants)
            order = order[i % len(order):] + order[:i % len(order)]
            for key in order:
                binary, requests = variants[key]
                elapsed = invoke(binary, case, requests, 1 if key == "single" else 4)
                if i:  # discard a warm-up for every variant
                    runs[key].append(elapsed)
        medians = {k: statistics.median(v) for k, v in runs.items()}
        record = dict(case=case, seconds=runs, medians=medians,
                      speedup=medians["before"] / medians["after"])
        if case == "sparse":
            info = sparse.stat()
            record.update(stride_mib=args.sparse_stride_mib, logical_bytes=info.st_size)
            if hasattr(info, "st_blocks"):
                record["allocated_bytes"] = info.st_blocks * 512
        print(json.dumps(record), flush=True)


def cache_sweep():
    """Run the actual server with a per-cap private cache, without an SSH login."""
    parser = argparse.ArgumentParser(prog="cas_lru.sh", description=cache_sweep.__doc__)
    default = Path(__file__).resolve().parents[1] / "target/release/bcmr"
    parser.add_argument("binary", type=Path, nargs="?", default=os.environ.get("BCMR", default))
    parser.add_argument("--caps", nargs="+", type=int, default=[16, 32, 64, 128, 256])
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args(sys.argv[2:])
    if min(args.caps + [args.rounds]) < 1:
        parser.error("cache capacities and round count must be positive")
    binary = args.binary.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("supply an executable bcmr binary or build with cargo build --release --locked")
    with tempfile.TemporaryDirectory(prefix="bcmr-cas-") as tmp:
        root = Path(tmp).resolve()
        env, remote = loopback_env(root)
        env.update(BENCH_DIRECT="1", BENCH_BCMR=str(binary))
        mib = 1024**2
        (root / "shared").write_bytes(os.urandom(64 * mib))

        def upload(name):
            proc = subprocess.run([binary, "copy", "--json", "--compress=none", "--direct=ssh",
                                   name, "bench:received"], cwd=root, env=env,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
            if proc.returncode:
                raise RuntimeError((proc.stdout[-512:], proc.stderr[-512:]))
            result = json.loads(proc.stdout.splitlines()[-1])
            destination = remote / "received"
            filecmp.clear_cache()
            if (result["status"] != "success" or result["backend"] != "serve"
                    or not filecmp.cmp(root / name, destination, shallow=False)):
                raise RuntimeError("cache benchmark did not produce a correct serve transfer")
            destination.unlink()
            return result.get("bytes_skipped", 0)

        for cap in args.caps:
            with tempfile.TemporaryDirectory(dir=root) as cache:
                env.update(BCMR_CAS_CAP_MB=str(cap), BCMR_CAS_DIR=cache)
                for r in range(1, args.rounds + 1):
                    (root / "unique").write_bytes(os.urandom(32 * mib))
                    reused = upload("shared")
                    upload("unique")
                    blocks = [p.stat().st_size for p in Path(cache).rglob("*.blk")]
                    if not blocks:
                        raise RuntimeError("scoped server cache was unavailable")
                    # Eviction runs before a PUT. A completed PUT can temporarily
                    # leave the cache above the eviction threshold.
                    print(json.dumps(dict(cap_mib=cap, round=r, blocks_after=len(blocks),
                                          bytes_after=sum(blocks), shared_bytes_reused=reused,
                                          shared_bytes=64 * mib)), flush=True)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--subsystem"]:
        subsystem()
    elif sys.argv[1:2] == ["--cache-sweep"]:
        cache_sweep()
    else:
        if not __debug__:
            raise SystemExit("run without -O so workload validation remains enabled")
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("before", type=Path)
        parser.add_argument("after", type=Path)
        parser.add_argument("--rounds", type=int, default=5)
        parser.add_argument("--delay-ms", type=float, default=8)
        parser.add_argument("--local-mib", type=int, default=128)
        parser.add_argument("--sparse-stride-mib", type=int, default=32)
        parser.add_argument("--sftp-mib", type=int, default=2)
        parser.add_argument("--files", type=int, default=1000)
        parser.add_argument("--cases", nargs="+", default=["dense", "small", "check", "download", "upload"],
                            choices=["dense", "dense-verify", "sparse", "small", "check",
                                     "download", "upload", "startup", *DIRECT_CASES, *MOVE_CASES])
        options = parser.parse_args()
        if (min(options.rounds, options.files, options.local_mib,
                options.sparse_stride_mib, options.sftp_mib) < 1
                or not math.isfinite(options.delay_ms) or options.delay_ms < 0):
            parser.error("expected positive rounds, file counts and sizes, and a nonnegative delay")
        for binary in (options.before, options.after):
            if not binary.is_file() or not os.access(binary, os.X_OK):
                parser.error(f"expected an executable file: {binary}")
        with tempfile.TemporaryDirectory(prefix="bcmr-bench-") as tmp:
            compare(options, Path(tmp))
