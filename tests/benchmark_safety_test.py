#!/usr/bin/env python3
"""Safety checks for the optional benchmark entry points. No network required."""
import contextlib
import importlib.util
import io
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


BENCH = Path(__file__).resolve().parents[1] / "bench"
SPEC = importlib.util.spec_from_file_location("bcmr_network_bench", BENCH / "network.py")
network = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(network)


@unittest.skipUnless(os.name == "posix", "requires a POSIX shell")
class BenchmarkSafetyTests(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory(prefix="bcmr bench 'literal; ")
        self.addCleanup(fixture.cleanup)
        self.root = Path(fixture.name)
        self.env = dict(os.environ, TMPDIR=str(self.root), BCMR=sys.executable,
                        PATH=str(self.root) + os.pathsep + os.environ["PATH"])
        ssh = self.root / "ssh"
        ssh.write_text('#!/bin/sh\ntouch "$TMPDIR/contacted"\nexit 1\n')
        ssh.chmod(0o755)

    def script(self, name, *args):
        return subprocess.run(["bash", BENCH / name, *args], stdin=subprocess.DEVNULL,
                              capture_output=True, env=self.env, cwd=self.root, timeout=15)

    def test_terminal_compare_rejects_bad_inputs_before_launch(self):
        marker = self.root / "ssh"
        for args in ((marker, self.root), (self.root, marker),
                     (marker, marker, "--rounds=0"), (marker, marker, "--columns=9999")):
            result = subprocess.run([sys.executable, BENCH / "compare_terminal.py", *args],
                                    capture_output=True, env=self.env, cwd=self.root, timeout=5)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertFalse((self.root / "contacted").exists())

    def test_workload_never_overwrites_an_existing_directory_or_symlink(self):
        existing = self.root / "existing"
        existing.mkdir()
        sentinel = existing / "keep"
        sentinel.write_bytes(b"unrelated")
        link = self.root / "symlink"
        link.symlink_to(existing, target_is_directory=True)
        for name in (existing, link):
            result = self.script("gen_workload.sh", name, "codebase-like")
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(link.is_symlink())
            self.assertEqual(sentinel.read_bytes(), b"unrelated")
            self.assertEqual(list(existing.iterdir()), [sentinel])
        new = self.root / "new"
        self.assertNotEqual(self.script("gen_workload.sh", new, "invalid").returncode, 0)
        self.assertFalse(new.exists())

    def test_no_implicit_host_or_option_like_target(self):
        for script in ("dedup_demo.sh", "run_fast.sh", "run_remote.sh"):
            for args in ([], ["-bad"], ["user@-bad"], ["bad;touch contacted"], ["host:dir"]):
                with self.subTest(script=script, args=args):
                    self.assertNotEqual(self.script(script, *args).returncode, 0)
                    self.assertFalse((self.root / "contacted").exists())

    def fake_ssh(self, host, script):
        self.assertEqual(host, "trial")
        # Accept only commands confined to this known, private fixture.
        self.assertNotIn("rm -r", script)
        self.assertNotIn("~", script)
        script = re.sub(r"'/tmp/(bcmr-bench\.[a-f0-9]{32})'",
                        lambda m: shlex.quote(str(self.root / m[1])), script)
        self.assertNotIn("'/tmp/bcmr-bench.", script)
        subprocess.run(["/bin/sh", "-c", script], cwd=self.root, capture_output=True,
                       check=True, timeout=5)
        return b"/unrelated/account/path"

    def test_cleanup_uses_generated_name_and_runs_on_exception(self):
        with patch.object(network, "ssh", self.fake_ssh):
            with self.assertRaisesRegex(RuntimeError, "stopped"):
                with network.workspace("trial") as (name, run):
                    self.assertRegex(name, r"^/tmp/bcmr-bench\.[0-9a-f]{32}$")
                    run("echo bytes > dst.bin")
                    raise RuntimeError("stopped")
            self.assertFalse((self.root / Path(name).name).exists())

    def test_cleanup_refuses_an_unowned_or_replaced_directory(self):
        with patch.object(network, "ssh", self.fake_ssh), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(subprocess.CalledProcessError):
                with network.workspace("trial") as (name, run):
                    run("echo unrelated > dst.bin; echo changed > .owner")
        self.assertEqual((self.root / Path(name).name / "dst.bin").read_text(), "unrelated\n")

    def test_compression_samples_change_every_cache_block(self):
        for kind in ("text", "mixed", "random"):
            path = self.root / kind
            network.generate(path, kind, 5)
            original = path.read_bytes()
            network.generate(path, kind, 5)
            current = path.read_bytes()
            self.assertEqual(len(current), 5 * network.MIB)
            for offset in range(0, len(current), 4 * network.MIB):
                self.assertNotEqual(original[offset:offset + 32], current[offset:offset + 32])


if __name__ == "__main__":
    unittest.main(verbosity=2)
