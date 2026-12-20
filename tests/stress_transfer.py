#!/usr/bin/env python3
"""Opt-in POSIX integrity checks for a built bcmr. Requires Python 3.9+ and jsonschema 4+."""
import argparse
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import tempfile
import time

from jsonschema import Draft202012Validator


SCHEMA = Path(__file__).resolve().parents[1] / "docs/ablation/bcmr-events.schema.json"
NAMES = ("长目录🍰", "方案-Δ", "arg $`x`", "[!]* ?", "a:℮", "line\nname",
         "tab\tin", " foo", "-dash", "quote'\"", "（花）", "😀\u200d🌿", "no\u202etxt",
         "Z\x1b[2J", "beta\u0301")


def environment(root):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("BCMR_", "XDG_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / "config"), TMPDIR=str(root),
               BCMR_JOBS_DIR=str(root / "jobs"), TERM="dumb")
    return dict(cwd=root, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, encoding="utf-8")


def tree(folder):
    return {p.relative_to(folder): p.read_bytes() if p.is_file() else None
            for p in folder.rglob("*")}


class Audit:
    def __init__(self, binary):
        self.binary = binary
        self.validator = Draft202012Validator(json.loads(SCHEMA.read_text(encoding="utf-8")))
        self.commands = 0
        self.records = 0

    def check_output(self, command, code, out, err, expected=0):
        assert code == expected and not err, (command, code, err[:200], out[-500:])
        assert out.endswith("\n") and "\x1b" not in out
        rows = [json.loads(line) for line in out.splitlines()]
        for row in rows:
            self.validator.validate(row)
        self.commands += 1
        self.records += len(rows)
        last = rows[-1]
        assert last["command"] == command, last
        if command == "check":
            assert len(rows) == 1 and last["in_sync"] == (code == 0), last
        else:
            assert sum(row["type"] == "result" for row in rows) == 1, last
            assert last["type"] == "result", last
            if expected:
                assert last["status"] == "error" and last["error_kind"] == "cancelled", last
            else:
                assert last["status"] == "success", last
        return last

    def invoke(self, root, command, *args, expected=0):
        p = subprocess.run([self.binary, "--json", command, *args],
                           timeout=30, **environment(root))
        return self.check_output(command, p.returncode, p.stdout, p.stderr, expected)

    def mixed(self, root, rng, i):
        src = root / "project"
        src.mkdir()
        (root / "outside").write_bytes(b"untouched")
        dirs = [src]
        for k in range(8):
            sub = rng.choice(dirs) / f"{k}__{rng.choice(NAMES)}"
            sub.mkdir()
            dirs.append(sub)
        for k in range(30):
            f = rng.choice(dirs) / f"{k:03d}_{rng.choice(NAMES)}"
            size = rng.choice((0, 1, 96, 4095, 4096, 4097, 8193, 65537, 1048577))
            f.write_bytes(rng.randbytes(size) if k % 3 else bytes(size))
            f.chmod(rng.choice((0o400, 0o600, 0o640, 0o644, 0o750)))
        original = tree(src)
        dst = root / "backup" / src.name
        self.invoke(root, "copy", "-rn", "project", "backup/")
        assert not dst.parent.exists()
        jobs = (1, 4, 16, 32)[i % 4]
        result = self.invoke(root, "copy", "-rV", "--reflink=disable", "-j", str(jobs),
                             "project", "backup/")
        assert result["verified"] and tree(dst) == original
        matched = self.invoke(root, "check", "-rV", "project", "backup/")
        assert matched["summary"]["hashed_files"] == 30, matched

        chosen = rng.choice(sorted(p for p, data in original.items() if data))
        changed = dst / chosen
        st = changed.stat()
        data = original[chosen]
        changed.chmod(0o600)
        changed.write_bytes(bytes([data[0] ^ 1]) + data[1:])
        os.utime(changed, ns=(st.st_atime_ns, st.st_mtime_ns))
        report = self.invoke(root, "check", "-rV", "project", "backup/", expected=1)
        assert report["summary"]["modified"] == 1 and tree(src) == original, report
        self.invoke(root, "move", "-rVy", "project", "moved/")
        assert not src.exists() and tree(root / "moved" / "project") == original
        self.invoke(root, "remove", "-ry", "backup", "moved")
        assert not (root / "backup").exists() and not (root / "moved").exists()
        assert (root / "outside").read_bytes() == b"untouched"

    def interrupt(self, root, i):
        src, dst = root / "data", root / "dest"
        src.mkdir()
        dst.mkdir()
        original = {f"样本-{k:02}-🧪.bin": os.urandom(96 * 1024) for k in range(80)}
        for name, data in original.items():
            (src / name).write_bytes(data)
        sig = (signal.SIGINT, signal.SIGTERM)[i % 2]
        args = [self.binary, "--json", "copy", "-rVfy", "-j16", "--reflink=disable",
                "--bandwidth-limit=6MiB", "data", "dest/"]
        with subprocess.Popen(args, **environment(root)) as child:
            try:
                wait_for_files(child, dst, ".bcmr.stage.*", 3)
                count = (2, 5, 9, 13, 22, 27)[i % 6]
                wait_for_files(child, dst, "*.bin", count)
                time.sleep((0, .001, .003, .01, .025, .06, .08, .12)[i // 6 % 8])
                child.send_signal(sig)
                out, err = child.communicate(timeout=10)
            finally:
                if child.poll() is None:
                    child.kill()
                    child.communicate(timeout=5)
            self.check_output("copy", child.returncode, out, err, 128 + sig)
        assert not list(dst.rglob(".bcmr*"))
        files = [p for p in dst.rglob("*") if p.is_file()]
        assert count <= len(files) < len(original)
        for f in files:
            assert f.relative_to(dst) == Path("data", f.name) and f.read_bytes() == original[f.name]
        assert tree(src) == {Path(k): v for k, v in original.items()}


def wait_for_files(child, folder, pattern, count):
    deadline = time.monotonic() + 10
    while len(list(folder.rglob(pattern))) < count:
        if child.poll() is not None:
            raise RuntimeError(f"copy exited too early {child.communicate()}")
        if time.monotonic() >= deadline:
            raise TimeoutError(f"waiting for {count} {pattern} files")
        time.sleep(.001)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--cases", type=int, default=24)
    parser.add_argument("--interrupts", type=int, default=48)
    args = parser.parse_args()
    if not __debug__ or os.name != "posix":
        parser.error("run on POSIX with Python assertions enabled")
    if min(args.cases, args.interrupts) < 0 or not (args.cases or args.interrupts):
        parser.error("provide nonnegative counts with at least one test")
    audit = Audit(args.binary.resolve(strict=True))
    rng = random.Random(123456)
    for i in range(args.cases):
        with tempfile.TemporaryDirectory(prefix="bcmr-mixed-") as tmp:
            audit.mixed(Path(tmp), rng, i)
    for i in range(args.interrupts):
        with tempfile.TemporaryDirectory(prefix="bcmr-interrupt-") as tmp:
            audit.interrupt(Path(tmp), i)
    print(json.dumps(dict(mixed=args.cases, interruptions=args.interrupts,
                          commands=audit.commands, records=audit.records)))


if __name__ == "__main__":
    main()
