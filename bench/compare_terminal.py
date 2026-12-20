#!/usr/bin/env python3
"""Compare terminal traffic for identical bandwidth-limited copies on POSIX."""
import argparse
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import resource
import select
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import time


def foreground():
    os.setsid()
    fcntl.ioctl(1, termios.TIOCSCTTY, 0)


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run_pty(command, env, columns):
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 20, columns, 0, 0))
        original = termios.tcgetattr(master)
        data = bytearray()
        started = time.perf_counter()
        cpu = child_cpu()
        with subprocess.Popen(command, cwd=env["HOME"], env=env, stdin=slave, stdout=slave,
                              stderr=slave, preexec_fn=foreground) as child:
            try:
                while time.perf_counter() - started < 20:
                    if not select.select([master], [], [], 0.01)[0]:
                        if child.poll() is not None:
                            break
                        continue
                    try:
                        chunk = os.read(master, 65536)
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
                    if not chunk:
                        break
                    data.extend(chunk)
                    if len(data) > 8 * 1024 * 1024:
                        raise RuntimeError("unexpectedly large terminal output")
                status = child.wait(timeout=2)
            finally:
                if child.poll() is None:
                    child.kill()
        elapsed = time.perf_counter() - started
        cpu = child_cpu() - cpu
        if status or termios.tcgetattr(master) != original:
            raise RuntimeError(f"command exit {status} or terminal mode not restored: {command}")
        return data, elapsed, cpu
    finally:
        os.close(slave)
        os.close(master)


def measure(binary, mode, root, source, columns):
    env = dict(HOME=str(root), PATH=os.environ["PATH"], TMPDIR=str(root), TERM="xterm-256color",
               COLORTERM="truecolor", COLORFGBG="15;0",
               LC_ALL="en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8")
    option = "--json" if mode == "json" else "--progress=" + mode
    command = [binary, "copy", "-rV", "-j4", "--reflink=disable", "--bandwidth-limit=1MiB", option]
    with tempfile.TemporaryDirectory(dir=root) as folder:
        output = Path(folder) / "copy"
        data, elapsed, cpu = run_pty([*command, source.name, str(output)], env, columns)
        for path in source.iterdir():
            if (output / path.name).read_bytes() != path.read_bytes():
                raise RuntimeError(f"output mismatch for {path.name}")
        if (mode == "off" and data) or (mode != "off" and b"verified" not in data.lower()):
            raise RuntimeError(f"unexpected {mode} receipt")
        if mode in ("json", "plain") and b"\x1b" in data:
            raise RuntimeError(f"terminal controls in {mode} output")
        if mode == "json":
            if not data.endswith(b"\n"):
                raise RuntimeError("truncated event stream")
            events = [json.loads(line) for line in data[:-1].split(b"\n")]
            if (sum(event["type"] == "result" for event in events) != 1
                    or events[-1]["type"] != "result" or not events[-1].get("verified")):
                raise RuntimeError("missing final verification")
        return dict(wall_secs=elapsed, cpu_secs=cpu, pty_bytes=len(data), csi=data.count(b"\x1b["),
                    alternate=data.count(b"\x1b[?1049h"), clears=data.count(b"\x1b[2J"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--columns", type=int, default=96)
    args = parser.parse_args()
    if not 1 <= args.rounds <= 30 or not 38 <= args.columns <= 256:
        parser.error("use 1–30 rounds and 38–256 columns")
    before, after = args.before.resolve(), args.after.resolve()
    if any(not path.is_file() or not os.access(path, os.X_OK) for path in (before, after)):
        parser.error("provide two executable files")
    variants = [("before", before, "tui"), ("inline", after, "tui"), ("plain", after, "plain"),
                ("json", after, "json"), ("off", after, "off")]
    hashes = {path: hashlib.sha256(path.read_bytes()).hexdigest() for path in (before, after)}
    samples = {key: [] for key, _, _ in variants}
    with tempfile.TemporaryDirectory(prefix="bcmr-pty-") as directory:
        root = Path(directory).resolve()
        source = root / "inputs"
        source.mkdir()
        for name in ("camera-01_sunrise.mov", "camera-02_山间清晨.mov",
                     "drone-03_coast.mov", "drone-04_valley.mov"):
            (source / name).write_bytes(os.urandom(512 * 1024))
        for trial in range(args.rounds + 1):
            for offset in range(len(variants)):
                key, binary, mode = variants[(trial + offset) % len(variants)]
                row = measure(binary, mode, root, source, args.columns)
                if key != "before" and (row["alternate"] or row["clears"]):
                    raise RuntimeError("candidate replaced the terminal screen")
                if trial:
                    samples[key].append(row)
    for key, binary, _ in variants:
        rows = samples[key]
        medians = {name: statistics.median(row[name] for row in rows) for name in rows[0]}
        print(json.dumps(dict(mode=key, columns=args.columns, binary_sha256=hashes[binary],
                              medians=medians, samples=rows)))


if __name__ == "__main__":
    main()
