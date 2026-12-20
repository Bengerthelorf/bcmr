#!/usr/bin/env python3
"""Exercise stdout as an Agent would. Install jsonschema >=4 for schema checks."""
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import time
import unittest

import star_copy_test as fixture

try:
    from jsonschema import Draft202012Validator
except ImportError:
    Draft202012Validator = None


@unittest.skipUnless(os.name == "posix", "uses the POSIX SSH fixture")
class JsonContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        schema = Path(__file__).resolve().parents[1] / "docs/ablation/bcmr-events.schema.json"
        document = json.loads(schema.read_text())
        cls.validator = None
        if Draft202012Validator is not None:
            Draft202012Validator.check_schema(document)
            cls.validator = Draft202012Validator(document)

    def setUp(self):
        fixture.SourceStarTests.setUp(self)
        self.env["BCMR_JOBS_DIR"] = str(self.root / "jobs")

    def events(self, *args, code=0):
        run = subprocess.run([fixture.BCMR, "--json", *map(str, args)],
                             cwd=self.local, env=self.env, stdin=subprocess.DEVNULL,
                             capture_output=True, timeout=30)
        self.assertEqual(run.returncode, code, run)
        self.assertEqual(run.stderr, b"", run)
        self.assertTrue(run.stdout.endswith(b"\n"), run)
        self.assertNotIn(b"\r", run.stdout)
        self.assertNotIn(b"\x1b", run.stdout)
        text = run.stdout.decode("utf-8")
        self.assertEqual(text.splitlines(), text[:-1].split("\n"))
        values = [json.loads(line) for line in text.splitlines()]
        for value in values:
            if self.validator is not None:
                self.validator.validate(value)
            for record in value if isinstance(value, list) else [value]:
                self.assertEqual(record["schema_version"], 1, run)
        return values

    def test_ssh_download_failure_never_masquerades_as_bad_arguments(self):
        fixture.inject_transport_before_exec(self, """
if host == 'legacy' and any(word.startswith('cat ') for word in words):
    if os.environ.get('LOGIN_REJECTION'):
        sys.stderr.write(os.environ['LOGIN_REJECTION'])
        sys.exit(255)
    sys.stdout.buffer.write(b'cut')
    sys.exit(0)
""")
        (self.home / "clip").write_bytes(b"payload")
        destination = self.local / "old"
        destination.write_bytes(b"previous")
        for rejection, expected in (("", "io_error"),
                                    ("Host key verification failed.", "host_key_verification_failed"),
                                    ("Permission denied (publickey).", "authentication_failed")):
            with self.subTest(expected=expected):
                self.env["LOGIN_REJECTION"] = rejection
                result = self.events("copy", "-fyV", "--direct=ssh", "legacy:clip", "old", code=2)[-1]
                self.assertEqual(result["error_kind"], expected, result)
                self.assertNotIn("verified", result)
                self.assertNotIn("file_state", result)
                if not rejection:
                    self.assertEqual(result["error"].count("3 bytes, expected 7"), 1)
                self.assertEqual(destination.read_bytes(), b"previous")
                self.assertEqual([destination], list(self.local.iterdir()))

    def test_local_failure_state_is_observed_only_for_one_pair(self):
        source = self.local / "短片.mov"
        source.write_bytes(b"original")
        output = self.local / "archive"
        output.mkdir()
        target = output / source.name
        target.write_bytes(b"existing")
        for command in ("copy", "move"):
            result = self.events(command, "-Vq", "--progress=off", source.name, "archive/", code=2)[-1]
            self.assertEqual(result["error_kind"], "already_exists")
            self.assertEqual(result["file_state"], {
                "source": "matches_initial", "destination": "matches_initial"})
            self.assertEqual(source.read_bytes(), b"original")
            self.assertEqual(target.read_bytes(), b"existing")
            self.assertNotIn("verified", result)
        self.assertNotIn("file_state", self.events("copy", "-n", source.name, "archive/")[-1])
        self.assertNotIn("file_state", self.events("copy", "-V", source.name, "other")[-1])

    def test_new_destination_during_cancellation_is_not_the_original(self):
        source = self.local / "source"
        source.write_bytes(os.urandom(256 * 1024))
        target = self.local / "target"
        target.write_bytes(b"old")
        replacement = self.local / "replacement"
        replacement.write_bytes(b"new")
        _, records = self.interrupt_when(
            ["copy", "-fyV", "--reflink=disable", "--bandwidth-limit=64KiB", "source", "target"],
            ".bcmr.stage.*", signal.SIGINT, lambda _: replacement.replace(target))
        self.assertEqual(records[-1]["file_state"], {
            "source": "matches_initial", "destination": "unconfirmed"})
        self.assertNotIn("verified", records[-1])
        self.assertEqual(target.read_bytes(), b"new")
        self.assertEqual(list(self.local.glob(".bcmr.stage.*")), [])

    def test_only_directory_work_never_implies_verified_files(self):
        (self.local / "empty/nested").mkdir(parents=True)
        for target in ("out", "fixture:out", "legacy:other"):
            with self.subTest(target=target):
                result = self.events("copy", "-rV", "empty", target)[-1]
                self.assertEqual(result["type"], "result")
                self.assertEqual(result["items_done"], 0)
                self.assertEqual(result["directories_prepared"], 2)
                self.assertEqual(result["bytes_transferred"], 0)
                self.assertNotIn("verified", result)

    def interrupt_when(self, args, pattern, stop_signal, before_signal=None, multiple=False):
        child = subprocess.Popen([fixture.BCMR, "--json", *args],
                                 cwd=self.local, env=self.env, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            deadline = time.monotonic() + 15
            while not (entries := list(self.local.glob(pattern))):
                if child.poll() is not None:
                    self.fail(f"exited before {pattern}: {child.communicate()}")
                if time.monotonic() >= deadline:
                    self.fail(f"did not reach {pattern}")
                time.sleep(0.001)
            if not multiple:
                self.assertEqual(len(entries), 1)
            if before_signal:
                before_signal(entries[0])
            child.send_signal(stop_signal)
            output, stderr = child.communicate(timeout=8)
            self.assertEqual(child.returncode, 128 + stop_signal, (output, stderr))
            self.assertEqual(stderr, "")
            records = [json.loads(line) for line in output.splitlines()]
            if self.validator is not None:
                for record in records:
                    self.validator.validate(record)
            self.assertEqual([r["type"] for r in records].count("result"), 1, records)
            self.assertEqual(records[-1]["type"], "result")
            self.assertEqual(records[-1]["status"], "error")
            self.assertEqual(records[-1]["error_kind"], "cancelled")
            return entries[0], records
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate(timeout=5)

    def test_cancellation_removes_only_the_original_stage(self):
        source = self.local / "source"
        source.write_bytes(b"a" * 256 * 1024)
        source.chmod(0o600)
        args = ["copy", "-V", "--reflink=disable", "--bandwidth-limit=64KiB", "source", "copied"]

        def replace(stage):
            self.assertEqual(stage.stat().st_mode & 0o077, 0)
            stage.rename(self.local / "saved")
            stage.write_bytes(b"independent")

        for sig in (signal.SIGINT, signal.SIGTERM):
            for replace_stage in (False, True):
                with self.subTest(signal=sig, replaced=replace_stage):
                    stage, records = self.interrupt_when(
                        args, ".bcmr.stage.*", sig, replace if replace_stage else None)
                    self.assertEqual(records[-1]["file_state"], {
                        "source": "matches_initial", "destination": "absent"})
                    self.assertFalse((self.local / "copied").exists())
                    self.assertTrue(source.exists())
                    if replace_stage:
                        self.assertEqual(stage.read_bytes(), b"independent")
                        stage.unlink()
                    else:
                        self.assertFalse(stage.exists())

    def test_parallel_cancel_after_partial_publication_leaves_no_private_stages(self):
        source = self.local / "many"
        source.mkdir()
        originals = {f"part-{i}.bin": bytes([i]) * (96 * 1024) for i in range(32)}
        for name, content in originals.items():
            (source / name).write_bytes(content)
        for sig in (signal.SIGINT, signal.SIGTERM):
            output = self.local / sig.name
            output.mkdir()
            self.interrupt_when(
                ["copy", "-rV", "-j8", "--reflink=disable", "--bandwidth-limit=1MiB",
                 "many", sig.name + "/"], sig.name + "/many/*.bin", sig, multiple=True)
            self.assertEqual(list(output.rglob(".bcmr.*")), [])
            published = list(output.rglob("*.bin"))
            self.assertTrue(published)
            self.assertLess(len(published), len(originals))
            for item in published:
                self.assertEqual(item.read_bytes(), originals[item.name])
            for name, content in originals.items():
                self.assertEqual((source / name).read_bytes(), content)

    def test_interruption_after_failed_target_ends_the_whole_operation(self):
        original = os.urandom(512 * 1024)
        (self.local / "source").write_bytes(original)
        (self.local / "first").write_bytes(b"independent")
        for command, sig in (("copy", signal.SIGINT), ("move", signal.SIGTERM)):
            with self.subTest(command=command, signal=sig):
                _, records = self.interrupt_when(
                    [command, "-V", "--bandwidth-limit=64KiB", "source",
                     "--to", "first", "--to", "second"], ".bcmr.stage.*", sig)
                first = next(r for r in records if r["type"] == "target" and r["index"] == 0)
                self.assertEqual(first["error_kind"], "already_exists")
                self.assertEqual(records[-1]["command"], command)
                self.assertEqual(records[-1]["targets_attempted"], 2)
                self.assertNotIn("file_state", records[-1])
                self.assertEqual((self.local / "source").read_bytes(), original)
                self.assertEqual((self.local / "first").read_bytes(), b"independent")
                self.assertFalse((self.local / "second").exists())
                self.assertEqual(list(self.local.glob(".bcmr.stage.*")), [])

    def test_sigterm_restores_local_quarantine_before_returning(self):
        source = self.local / "source"
        destination = self.local / "destination"
        # Matching sparse files take the move-resume path. A second content
        # comparison happens while the source is in its private directory.
        for item in (source, destination):
            with item.open("wb") as f:
                f.write(b"original")
                f.truncate(128 * 1024 * 1024)
        self.interrupt_when(["move", "--append", "-fy", "source", "destination"],
                            ".bcmr.move.*/entry", signal.SIGTERM)
        self.assertEqual(list(self.local.glob(".bcmr.move.*")), [])
        for item in (source, destination):
            self.assertEqual(item.stat().st_size, 128 * 1024 * 1024)
            with item.open("rb") as f:
                self.assertEqual(f.read(8), b"original")

    def test_targets_scan_and_final_summary(self):
        name = "first\r\nsecond\u2028third\u0085中文"
        (self.local / name).write_bytes(b"hello")
        args = ("-v", "-V", "--reflink=disable", name, "--to", "a", "--to", "b")
        plan = self.events("copy", "-n", *args)
        self.assertEqual([r["path"] for r in plan if r["type"] == "plan"], [name, name])
        self.assertEqual([r["file_size"] for r in plan if r["type"] == "plan"], [5, 5])
        self.assertEqual(plan[-1]["bytes_planned"], 10)
        self.assertEqual(plan[-1]["bytes_transferred"], 0)
        self.assertNotIn("verified", plan[-1])
        records = self.events("copy", *args)
        self.assertEqual([r["index"] for r in records if r["type"] == "target"], [0, 1])
        progress = [row for row in records if row["type"] == "progress"]
        self.assertEqual({(row["target_index"], row["targets_total"]) for row in progress},
                         {(0, 2), (1, 2)})
        self.assertEqual([r["type"] for r in records if r["type"] == "result"], ["result"])
        self.assertTrue(records[-1]["verified"])
        self.assertEqual(records[-1]["bytes_transferred"], 10)
        self.assertEqual(records[-1]["targets_attempted"], 2)
        partial = self.events("move", name, "--to", "c", "--to", "a", code=2)
        self.assertEqual(partial[-1]["targets_failed"], 1)
        self.assertEqual(partial[-1]["error_kind"], "already_exists")
        self.assertTrue((self.local / name).exists())
        self.assertNotIn("verified", partial[-1])
        removal = self.events("remove", "-n", "a", "b", "c")
        self.assertEqual(removal[-1]["bytes_planned"], 15)
        self.events("remove", "-y", "a", "b", "c")

    def test_parallel_samples_are_bounded_per_target_without_truncating_totals(self):
        source = self.local / "reels"
        source.mkdir()
        size = 128 * 1024
        for index in range(16):
            (source / f"第{index}集.mov").write_bytes(os.urandom(size))
        targets = ["archive", "mirror"]
        for target in targets:
            (self.local / target).mkdir()
        records = self.events("copy", "-rVq", "-j16", "--progress=off", "--reflink=disable",
                              "--bandwidth-limit=1MiB", "reels", "--to", "archive", "--to", "mirror")
        for index, target in enumerate(targets):
            samples = [row for row in records if row["type"] == "progress"
                       and row["target_index"] == index]
            self.assertTrue(any(row.get("active_count", 0) > 8 for row in samples))
            for row in samples:
                workers = row.get("active_files", [])
                self.assertEqual(len(workers), min(row.get("active_count", 0), 8))
                self.assertEqual(len({worker["slot"] for worker in workers}), len(workers))
            for item in source.iterdir():
                self.assertEqual((self.local / target / "reels" / item.name).read_bytes(),
                                 item.read_bytes())
        self.assertEqual([row["type"] for row in records if row["type"] != "progress"],
                         ["target", "target", "result"])
        self.assertEqual(records[-1]["bytes_transferred"], 32 * size)
        self.assertEqual(records[-1]["items_done"], 32)
        self.assertTrue(records[-1]["verified"])

    def test_parallel_file_progress_and_verification_are_not_publication(self):
        self.env["SSH_CONNECTION"] = "127.0.0.1 40000 127.0.0.1 22"
        tree = self.local / "reels"
        tree.mkdir()
        for index in range(4):
            (tree / f"第{index}集.mov").write_bytes(os.urandom(128 * 1024))
        for backend, source, dest, flags in (
                ("local", "reels", "archive", ["-j4"]),
                ("serve", "reels", "fixture:incoming", ["-P4"]),
                ("direct", "fixture:incoming", "return", ["-P4", "--direct=direct"])):
            with self.subTest(backend=backend):
                records = self.events("copy", "-rV", "--progress=off", "--bandwidth-limit=320KiB",
                                      *flags, source, dest)
                self.assertEqual(records[-1]["backend"], backend)
                self.assertEqual(records[-1]["bytes_transferred"], 512 * 1024)
                self.assertEqual(records[-1]["items_done"], 4)
                self.assertTrue(records[-1]["verified"])
                progress = [record for record in records if record["type"] == "progress"]
                self.assertTrue(any(record.get("active_count", 0) > 1 for record in progress))
                self.assertTrue(any(record.get("verification") == "pending" for record in progress))
                self.assertEqual(progress[-1].get("active_count"), 0)
                self.assertNotEqual(progress[-1].get("verification"), "verifying")
                for record in progress:
                    self.assertNotIn("verified", record)
                    self.assertLessEqual(record["file_size"], 128 * 1024)
                    self.assertLessEqual(record["file_progress"], record["file_size"])
                    workers = record.get("active_files", [])
                    self.assertEqual(len(workers), min(record.get("active_count", 0), 8))
                    self.assertEqual(len({worker["slot"] for worker in workers}), len(workers))
                    for worker in workers:
                        self.assertIn("集.mov", worker["file"])
                        self.assertEqual(worker["file_size"], 128 * 1024)
                        self.assertLessEqual(worker["file_progress"], worker["file_size"])
                        self.assertLessEqual(worker["bytes_skipped"], worker["file_progress"])
                        self.assertIsInstance(worker["verifying"], bool)
                        if worker["verifying"]:
                            self.assertEqual(record.get("verification"), "verifying")
        for source in tree.iterdir():
            self.assertEqual((self.local / "return" / source.name).read_bytes(), source.read_bytes())

    def test_verification_readback_is_not_payload_or_success(self):
        fixture.delay_relay_verification(self)
        source = self.home / "clip.mov"
        source.write_bytes(os.urandom(128 * 1024))
        records = self.events("copy", "-V", "fixture:clip.mov", "second:delivered")
        progress = [record for record in records if record["type"] == "progress"]
        checking = [record for record in progress if record.get("verification") == "verifying"]
        self.assertTrue(checking, records)
        for record in checking:
            self.assertEqual(record["phase"], "finalizing")
            self.assertEqual(record["items_done"], 0)
            self.assertNotIn("eta_secs", record)
        for record in progress:
            self.assertNotIn("verified", record)
        self.assertEqual(records[-1]["type"], "result")
        self.assertTrue(records[-1]["verified"])
        self.assertEqual(records[-1]["bytes_transferred"], source.stat().st_size)

    def test_move_plan_does_not_double_count_cleanup_or_claim_a_rename_was_hashed(self):
        for index, size in enumerate((13, 17)):
            (self.local / f"tree{index}").mkdir()
            (self.local / f"tree{index}" / "file").write_bytes(bytes(size))
        args = ("tree0", "tree1")
        planned = self.events("move", "-rnV", *args, "--to", "east/", "--to", "west/")
        self.assertEqual(planned[-1]["bytes_planned"], 60)
        self.assertEqual(planned[-1]["bytes_done"], 0)
        self.assertEqual(sum(record.get("action") == "remove_source" for record in planned), 2)
        for flags, dest in (("-rV", "moved"), ("-rfyV", "again")):
            records = self.events("move", flags, *args, dest + "/")
            self.assertEqual(records[-1]["bytes_renamed"], 30)
            self.assertEqual(records[-1]["bytes_transferred"], 0)
            self.assertTrue(records[-1]["verification_requested"])
            self.assertNotIn("verified", records[-1])
            args = tuple(str(Path(dest) / Path(name).name) for name in args)

    def test_checks_differentiate_differences_and_errors(self):
        (self.local / "src").write_bytes(b"first")
        (self.local / "dst").write_bytes(b"other")
        failure, = self.events("check", "missing", "dst", code=2)
        self.assertEqual(failure["status"], "error")
        difference, = self.events("check", "-V", "src", "dst", code=1)
        self.assertEqual(difference["status"], "success")
        self.assertFalse(difference["in_sync"])
        self.assertEqual(difference["summary"]["hashed_files"], 1)
        self.assertEqual(difference["summary"]["modified"], 1)
        for mode in ([], ["-V"], ["--no-hash"]):
            match, = self.events("check", *mode, "src", "src")
            self.assertTrue(match["in_sync"])

    def test_background_success_and_failure_are_separate_from_submission(self):
        self.assertEqual(self.events("status"), [[]])
        (self.local / "src").write_text("data")
        for source, state, code in (("src", "done", 0), ("missing", "failed", 2)):
            submitted, = self.events("--background", "copy", source, "dest-" + source)
            job = submitted["job_id"]
            watched = self.events("status", job, "--watch", code=code)
            self.assertEqual(watched[0], submitted)
            self.assertEqual(watched[-1]["type"], "result")
            self.assertEqual(sum(e["type"] == "result" for e in watched), 1)
            self.assertEqual(self.events("status", job, "--watch", "--progress=off", code=code), watched)
            snapshot, = self.events("status", job)
            self.assertEqual(snapshot["state"], state)
            self.assertEqual(snapshot["latest"], watched[-1])
        self.assertEqual(len(self.events("status")[0]), 2)
        self.events("status", "--gc")

    def test_watcher_signal_does_not_report_a_job_result(self):
        jobs = Path(self.env["BCMR_JOBS_DIR"])
        jobs.mkdir(mode=0o700)
        log = jobs / "running.jsonl"
        header = dict(schema_version=1, command="copy", type="submitted", job_id="running",
                      pid=os.getpid(), log=str(log))
        log.write_text(json.dumps(header) + "\n")
        for stop, code in [(signal.SIGINT, 130), (signal.SIGTERM, 143)]:
            with self.subTest(stop=stop), subprocess.Popen(
                    [fixture.BCMR, "--json", "status", "running", "--watch", "--progress=tui"],
                    cwd=self.local, env=self.env, stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE) as watcher:
                try:
                    self.assertTrue(select.select([watcher.stdout], [], [], 8)[0])
                    self.assertEqual(json.loads(watcher.stdout.readline()), header)
                    watcher.send_signal(stop)
                    self.assertEqual(watcher.communicate(timeout=5), (b"", b""))
                    self.assertEqual(watcher.returncode, code)
                finally:
                    if watcher.poll() is None:
                        watcher.kill()
        self.assertEqual(log.read_text(), json.dumps(header) + "\n")
        self.assertEqual(self.events("status", "running")[0]["state"], "scanning")

    def test_background_fallback_and_plain_replay(self):
        (self.home / "sample").write_bytes(os.urandom(32 * 1024))
        submitted, = self.events("--background", "copy", "-V", "legacy:sample", "out")
        command = ["status", submitted["job_id"], "--watch"]
        events = self.events(*command)
        self.assertTrue(any(row.get("fallback") and row.get("backend") == "ssh"
                            for row in events if row["type"] == "progress"))
        self.assertTrue(events[-1]["fallback_reasons"])
        for style in ["auto", "plain", "inline", "tui", "off"]:
            with self.subTest(style=style):
                output = subprocess.check_output([fixture.BCMR, *command, f"--progress={style}"],
                                                 env=self.env, cwd=self.local, timeout=10)
                self.assertNotIn(b"\x1b", output)
                self.assertEqual(output.count(b"Done:"), 1)
                self.assertEqual(output.count(b"\n"), 1 if style == "off" else len(events))
                self.assertIn(b"verified | SSH (fallback)", output.splitlines()[-1])

    def test_plain_watch_labels_previews_and_escapes_multiline_targets(self):
        name = "input\n\x1b[2J"
        (self.local / name).write_bytes(b"file")
        submitted, = self.events("--background", "copy", "-nV", name, "--to", "first\nout",
                                 "--to", "second")
        command = ["status", submitted["job_id"], "--watch"]
        events = self.events(*command)
        result = subprocess.run([fixture.BCMR, *command, "--progress=plain"], env=self.env,
                                cwd=self.local, capture_output=True, timeout=10, check=True)
        self.assertEqual(result.stderr, b"")
        self.assertNotIn(b"\x1b", result.stdout)
        self.assertNotIn(b"verified", result.stdout)
        self.assertEqual(len(result.stdout.splitlines()), len(events))
        self.assertIn(b"Preview: 8 B", result.stdout.splitlines()[-1])
        self.assertEqual([path.name for path in self.local.iterdir()], [name])

    def test_background_cancellation_is_terminal_for_watch_and_status(self):
        source = self.local / "slow-source"
        source.write_bytes(b"x" * 512 * 1024)
        record, = self.events("--background", "copy", "--reflink=disable",
                              "--bandwidth-limit=64KiB", source, "unfinished")
        self.assertEqual(record["type"], "submitted")
        deadline = time.monotonic() + 5
        while not list(self.local.glob(".bcmr.stage.*")):
            if time.monotonic() >= deadline:
                self.fail("worker did not create its stage")
            time.sleep(0.01)
        os.kill(record["pid"], signal.SIGTERM)
        job = record["job_id"]
        watched = self.events("status", job, "--watch", code=2)
        self.assertEqual(watched[0], record)
        self.assertEqual(sum(r["type"] == "result" for r in watched), 1)
        self.assertEqual(watched[-1]["error_kind"], "cancelled")
        current, = self.events("status", job)
        self.assertEqual(current["state"], "interrupted")
        self.assertEqual(current["latest"], watched[-1])
        self.assertTrue(source.exists())
        self.assertFalse((self.local / "unfinished").exists())
        self.assertEqual(list(self.local.glob(".bcmr.stage.*")), [])

    def test_inspection_and_diagnostics(self):
        (self.home / "file").write_text("payload")
        for command in ("du", "ls", "hash", "stat"):
            report, = self.events(command, "fixture:file")
            self.assertEqual(report["command"], command)
        self.events("ls", "fixture:.")
        self.events("du", "fixture:.")
        self.events("doctor")
        report, = self.events("deploy", "invalid host", code=2)
        self.assertEqual(report["failed"], 1)

    def test_mixed_streams_and_invalid_arguments_stop_early(self):
        for args in (("init", "zsh"), ("completions", "zsh"), ("serve",),
                     ("copy", "-j0", "a", "b"), ("copy", "--bad-option")):
            with self.subTest(args=args):
                result, = self.events(*args, code=2)
                self.assertEqual(result["error_kind"], "invalid_input")
                self.assertEqual(result["type"], "result")


if __name__ == "__main__":
    unittest.main(verbosity=2)
