#!/usr/bin/env python3
"""Exercise the installed terminal emulator with an isolated socket and SSH fixture."""
import json
import os
import shutil
import subprocess
import sys
import time
import unittest

import star_copy_test as fixture


@unittest.skipUnless(shutil.which("tmux"), "tmux not installed")
class TmuxInlineTests(unittest.TestCase):
    def setUp(self):
        fixture.SourceStarTests.setUp(self)
        self.socket = self.root / ".m"
        self.jobs = self.root / "jobs"
        self.env["BCMR_JOBS_DIR"] = str(self.jobs)
        self.env.update(TERM="xterm-256color", COLORTERM="truecolor", SHELL="/bin/sh",
                        HISTFILE="/dev/null", SSH_CONNECTION="127.0.0.1 40000 127.0.0.1 22",
                        LC_ALL="en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8")
        for key in ("TMUX", "TMUX_PANE", "NO_COLOR", "ENV", "BASH_ENV"):
            self.env.pop(key, None)
        self.tmux("new-session", "-d", "-s", "ui", "-x", 100, "-y", 20, "/bin/sh -i")
        self.addCleanup(self.tmux, "kill-server", check=False)
        self.tmux("set", "-g", "status", "off")
        self.resize(100, 20)
        for name in ("archive", "exports"):
            (self.local / name).mkdir()
        (self.local / "notes.md").write_text("seed")
        self.send('export TERM=tmux-256color; PS1="❯ "')
        self.wait_for(lambda value: value.endswith("❯"))
        self.send("ls")
        self.wait_for(lambda value: "notes.md" in value and value.endswith("❯"))

    def tmux(self, *args, check=True):
        result = subprocess.run(
            ["tmux", "-u", "-f", "/dev/null", "-S", str(self.socket), *map(str, args)],
            cwd=self.local, env=self.env, timeout=6, text=True, capture_output=True)
        if check:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def send(self, command):
        self.tmux("send-keys", "-l", "--", command)
        self.tmux("send-keys", "Enter")

    def resize(self, width, height):
        self.tmux("resize-window", "-x", width, "-y", height)
        device = self.tmux("display-message", "-p", "#{pane_tty}").strip()
        descriptor = os.open(device, os.O_RDONLY | os.O_NOCTTY | os.O_NONBLOCK)
        try:
            self.wait_for(lambda _: os.get_terminal_size(descriptor) == (width, height))
        finally:
            os.close(descriptor)

    def screen(self, history=False):
        options = ("-S", "-220", "-J") if history else ()
        return self.tmux("capture-pane", "-p", *options).rstrip()

    def wait_for(self, condition, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            screen = self.screen()
            if condition(screen):
                return screen
            time.sleep(0.04)
        self.fail(f"timed out in pane:\n{self.screen(history=True)}")

    def finish(self, expected):
        self.wait_for(lambda value: expected in value and value.endswith("❯"))
        history = self.screen(history=True)
        self.assertIn("❯ ls", history)
        self.assertIn("notes.md", history)
        self.assertNotRegex(history, r"⠋|⠙|⠹|⠸|⠼|⠴|⠦|⠧|⠇|⠏|━|└─|├─|BLAKE3 pending")
        self.assertEqual(self.tmux("display-message", "-p", "#{alternate_on}").strip(), "0")
        return history

    def test_single_file_uses_two_rows_and_collapses_once(self):
        source = self.local / "clip.mov"
        source.write_bytes(os.urandom(320 * 1024))
        command = "bcmr copy -V --bandwidth-limit=160KiB clip.mov exports/"
        self.send(command)
        live = self.wait_for(lambda value: "ETA " in value and "KiB/s" in value)
        self.assertIn("❯ " + command, live)
        rows = live.split(command, 1)[1].strip().splitlines()
        self.assertEqual(len(rows), 2, live)
        first, second = rows
        self.assertRegex(first, r"Copying +━.*\d+% +.*KiB/s +ETA \d+:\d+")
        self.assertIn("Local", second)
        self.assertIn("BLAKE3 pending", second)
        self.resize(80, 16)
        self.wait_for(lambda value: "Local" in value and "ETA " in value)
        history = self.finish("verified")
        self.assertEqual(history.count("✓ Copied 1 file"), 1)
        self.assertEqual((self.local / "exports/clip.mov").read_bytes(), source.read_bytes())

    def test_parallel_unicode_resize_and_history(self):
        source = self.local / "footage"
        source.mkdir()
        for index in range(4):
            (source / f"0{index}_山间清晨.mov").write_bytes(os.urandom(256 * 1024))
        self.send("seq 30")
        self.wait_for(lambda value: value.endswith("29\n30\n❯"))
        self.send("bcmr copy -rV -j4 --progress=tui --bandwidth-limit=300KiB footage archive/")
        live = self.wait_for(lambda value: "4 active" in value and value.count("山间清晨") == 4)
        self.assertEqual(live.count("├─"), 3)
        self.assertEqual(live.count("└─"), 1)
        self.assertEqual(self.tmux("display-message", "-p", "#{alternate_on}").strip(), "0")
        for width, height in [(68, 14), (38, 9), (30, 6), (98, 20)]:
            self.resize(width, height)
            time.sleep(0.22)
            frame = self.screen()
            self.assertEqual(frame.count("Copying"), 1, frame)
            self.assertIn("ETA ", frame)
            self.assertIn("KiB/s", frame)
            if width == 38:
                self.assertLessEqual(len(frame.split("Copying", 1)[1].splitlines()), height - 2)
                self.assertIn("山间清晨", frame)
        history = self.finish("verified")
        self.assertIn("✓ Copied 4 files", history)
        self.assertIn("❯ bcmr copy -rV -j4", history)
        for path in source.iterdir():
            self.assertEqual((self.local / "archive/footage" / path.name).read_bytes(), path.read_bytes())

    def test_compact_parallel_names_keep_shot_numbers_and_distinct_parents(self):
        self.resize(58, 14)
        source = self.local / "footage"
        names = ["001_山间清晨.mov", "002_山间清晨.mov",
                 "camera-a/shot_045.mov", "camera-b/shot_045.mov"]
        for name in names:
            path = source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(os.urandom(256 * 1024))
        self.send("bcmr copy -rV -j4 --bandwidth-limit=400KiB footage archive/")
        live = self.wait_for(lambda frame: "4 active" in frame and "└─" in frame)
        details = [line for line in live.splitlines() if line.startswith(("  ├─ ", "  └─ "))]
        self.assertEqual(len(details), 4, live)
        for marker in ("001", "002", "a/", "b/"):
            self.assertEqual(sum(marker in line for line in details), 1, live)
        self.assertTrue(all(".mov" in line for line in details), live)
        self.finish("verified")
        for name in names:
            self.assertEqual((self.local / "archive/footage" / name).read_bytes(),
                             (source / name).read_bytes())

    def test_parallel_resize_at_top_of_fresh_terminal(self):
        source = self.local / "raw"
        source.mkdir()
        for index in range(4):
            (source / f"{index}_山间清晨.mov").write_bytes(os.urandom(144 * 1024))
        self.send("clear")
        self.wait_for(lambda value: value == "❯")
        self.send("ls")
        self.wait_for(lambda value: value.startswith("❯ ls\n") and "notes.md" in value and value.endswith("❯"))
        self.send("bcmr copy -rV -j4 --bandwidth-limit=224KiB raw archive/")
        self.wait_for(lambda value: "4 active" in value and "├─" in value)
        self.resize(80, 16)
        self.wait_for(lambda value: value.count("山间清晨") == 4 and "ETA " in value)
        self.resize(100, 20)
        history = self.finish("verified")
        self.assertEqual(history.count("✓ Copied 4 files"), 1)
        self.assertNotIn("Copying", history)
        for path in source.iterdir():
            self.assertEqual((self.local / "archive/raw" / path.name).read_bytes(), path.read_bytes())

    def test_suspending_and_interrupting_does_not_claim_success(self):
        source = self.local / "payload"
        source.write_bytes(os.urandom(1024 * 1024))
        target = self.local / "exports/payload"
        target.write_bytes(b"original")
        self.send("bcmr copy -fyV --bandwidth-limit=128KiB payload exports/")
        self.wait_for(lambda value: "Copying" in value)
        self.tmux("send-keys", "C-z")
        self.wait_for(lambda value: value.endswith("❯") and "Copying" not in value)
        self.send("fg")
        self.wait_for(lambda value: "Copying" in value)
        self.tmux("send-keys", "C-c")
        history = self.finish("Cancelled")
        self.assertIn("Source kept. Original destination still present.", history)
        self.assertNotIn("✓ Copied", history)
        self.send("echo STATUS=$?")
        self.wait_for(lambda value: "STATUS=130" in value)
        self.assertTrue(source.exists())
        self.assertEqual(target.read_bytes(), b"original")
        self.assertEqual(list(target.parent.glob(".bcmr*")), [])

    def test_prompt_requires_a_complete_answer_and_cancels_on_a_new_line(self):
        target = self.local / "archive/notes.md"
        target.write_text("prior")
        for command, prompt, keys, code in [
            ("copy -fV notes.md archive/", "[y/N]", ("C-c",), 130),
            ("move -fV notes.md archive/", "[y/N]", ("y", "C-d", "C-d"), 1),
            ("remove notes.md", "[y/N]", ("C-d",), 1),
            ("remove -i notes.md", "(y/N)", ("yes", "C-d", "C-d"), 1),
        ]:
            with self.subTest(command=command):
                self.send("bcmr " + command)
                self.wait_for(lambda value: value.endswith(prompt))
                self.tmux("send-keys", *keys)
                self.wait_for(lambda value: value.endswith("❯"))
                history = self.screen(history=True).rsplit("bcmr " + command, 1)[-1]
                self.assertRegex(history, r"\n(?:  × Cancelled|Error: Operation cancelled)")
                self.assertNotRegex(history, r"✓|verified|ETA ")
                self.send("echo STATUS=$?")
                self.wait_for(lambda value: value.endswith(f"STATUS={code}\n❯"))
                self.assertEqual((self.local / "notes.md").read_text(), "seed")
                self.assertEqual(target.read_text(), "prior")

    def test_background_watch_can_detach_and_rejoin_without_replaying_every_tick(self):
        source = self.local / "clips"
        source.mkdir()
        for index in range(4):
            (source / f"{index}_山间清晨.mov").write_bytes(os.urandom(224 * 1024))
        submitted = subprocess.check_output(
            [fixture.BCMR, "--background", "--json", "copy", "-rV", "-j4", "--reflink=disable",
             "--bandwidth-limit=224KiB", "clips", "archive/"],
            env=self.env, cwd=self.local, timeout=10)
        job = json.loads(submitted)["job_id"]
        command = f"bcmr status {job} --watch"
        try:
            self.send(command)
            live = self.wait_for(lambda value: "4 active" in value and "KiB/s" in value)
            self.assertEqual(live.count("山间清晨"), 4)
            self.assertIn("ETA ", live)
            self.assertIn("BLAKE3 pending", live)
            self.tmux("send-keys", "C-c")
            history = self.finish("stopped watching")
            self.assertNotIn("Job complete", history)
            self.send("echo STATUS=$?")
            self.wait_for(lambda value: value.endswith("STATUS=130\n❯"))
            self.send(command + " --progress=tui")
            history = self.finish("BLAKE3 verified")
            self.assertEqual(history.count("✓ Job complete"), 1)
            self.assertNotIn("ETA ", history)
            self.assertNotIn("山间清晨", history)
        finally:
            replay = subprocess.check_output([fixture.BCMR, "--json", "status", job, "--watch"],
                                             env=self.env, cwd=self.local, timeout=15)
        records = [json.loads(line) for line in replay.splitlines()]
        self.assertGreater(sum(row["type"] == "progress" for row in records), 5)
        self.assertTrue(records[-1]["verified"])
        self.assertEqual(records[-1]["items_done"], 4)
        for path in source.iterdir():
            self.assertEqual((self.local / "archive/clips" / path.name).read_bytes(), path.read_bytes())

    def test_watch_pins_log_and_never_paints_control_sequences_from_events(self):
        self.jobs.mkdir(mode=0o700)
        log = self.jobs / "sample.jsonl"
        header = json.dumps(dict(type="submitted", job_id="sample", pid=os.getpid())) + "\n"
        sample = dict(type="progress", operation="\x1b[2J\nfake", file="a\x1b[2J\nb",
                      bytes_done=10, bytes_total=20, speed_bps=8192, eta_secs=17,
                      backend="serve", fallback=True, target_index=2, targets_total=4)
        log.write_text(header + json.dumps(sample) + "\n")
        self.send("bcmr status sample --watch")
        live = self.wait_for(lambda value: "ETA 00:17" in value)
        self.assertIn("target 3/4", live)
        self.assertIn("SSH (serve) (fallback)", live)
        self.assertIn("❯ ls", live)
        self.assertNotIn("fake", live)
        self.assertIn(r"\u{1b}[2J\nb", live)
        original = self.jobs / "original"
        log.rename(original)
        log.write_text(header + json.dumps(sample) + '\n{"type":"result","status":"success"}\n')
        stale = self.wait_for(lambda value: "Waiting for job update" in value)
        self.assertNotIn("ETA ", stale)
        with original.open("a") as writer:
            sample.update(bytes_done=20, verification="verifying", phase="finalizing")
            print(json.dumps(sample), file=writer, flush=True)
            self.wait_for(lambda value: "Finalizing" in value and "Verifying BLAKE3" in value)
            print(json.dumps(dict(type="result", status="error", error="verification failed")), file=writer)
        history = self.finish("verification failed")
        self.assertNotIn("✓", history)
        self.assertNotIn("Finalizing", history)

    def test_finished_watch_skips_old_frames_and_prioritizes_route_and_verification(self):
        self.jobs.mkdir(mode=0o700)
        records = [
            dict(type="submitted", job_id="short", pid=os.getpid()),
            dict(type="progress", operation="Downloading", file="clip", bytes_done=17, bytes_total=20),
            dict(type="result", status="success", backend="ssh", verified=True,
                 bytes_total=20, duration_secs=2, fallback_reasons=["serve_unavailable"]),
        ]
        (self.jobs / "short.jsonl").write_text("".join(json.dumps(record) + "\n" for record in records))
        for width, route in [(38, "SSH (fallback)"), (27, "SSH")]:
            self.resize(width, 12)
            self.send("bcmr status short --watch")
            self.wait_for(lambda value: value.endswith(f"✓ Done · {route} · verified\n❯"))
            history = self.screen(history=True)
            self.assertNotIn("clip", history)
            self.assertNotIn("Downloading", history)

    def test_keyboard_interrupt_allows_serve_to_unwind_before_cleanup(self):
        source = self.local / "clip.mov"
        source.write_bytes(os.urandom(640 * 1024))
        for transport in ("direct", "ssh"):
            with self.subTest(transport=transport):
                target = self.home / transport
                target.write_bytes(b"original")
                self.send(f"bcmr copy -fyV --direct={transport} --bandwidth-limit=144KiB "
                          f"clip.mov fixture:{transport}")
                self.wait_for(lambda value: "Uploading" in value and "KiB/s" in value)
                self.tmux("send-keys", "C-c")
                history = self.finish("Cancelled")
                self.assertNotIn("✓ Uploaded", history)
                self.send(f"echo {transport}-exit=$?")
                self.wait_for(lambda value: f"{transport}-exit=130" in value)
                self.assertEqual(target.read_bytes(), b"original")
                self.assertEqual(list(self.home.rglob(".bcmr.upload.*")), [])
                self.assertEqual(list(self.home.rglob(".bcmr.receive.*")), [])

    def test_download_interrupt_preserves_existing_target_and_history(self):
        (self.home / "clip.mov").write_bytes(os.urandom(640 * 1024))
        for transport, host in (("direct", "fixture"), ("ssh", "fixture"), ("ssh", "legacy")):
            with self.subTest(transport=transport, host=host):
                name = f"{host}-{transport}"
                target = self.local / name
                target.write_bytes(b"original")
                self.send(f"bcmr copy -fyV --direct={transport} --bandwidth-limit=144KiB "
                          f"{host}:clip.mov {name}")
                self.wait_for(lambda value: "Downloading" in value and "KiB/s" in value)
                self.tmux("send-keys", "C-c")
                history = self.finish("Cancelled")
                self.assertNotIn("✓ Downloaded", history)
                self.send(f"echo {name}-exit=$?")
                self.wait_for(lambda value: f"{name}-exit=130" in value)
                self.assertEqual(target.read_bytes(), b"original")
                self.assertEqual(list(self.local.rglob(".bcmr.receive.*")), [])

    def test_verification_failure_keeps_destination(self):
        source = self.local / "input"
        source.write_bytes(os.urandom(96 * 1024))
        (self.local / "exports/input").write_bytes(b"original")
        self.send("bcmr copy -fyV --test-mode=corrupt_before_finalize --bandwidth-limit=96KiB input exports/")
        history = self.finish("Verification failed")
        self.assertIn("Source kept. Original destination still present.", history)
        self.assertNotIn("✓ Copied", history)
        self.assertEqual((self.local / "exports/input").read_bytes(), b"original")
        self.assertEqual(list((self.local / "exports").glob(".bcmr*")), [])

    def test_relay_verification_precedes_publication_and_collapses(self):
        fixture.delay_relay_verification(self)
        source = self.home / "clip.mov"
        source.write_bytes(os.urandom(128 * 1024))
        target = self.second / "delivered"
        self.send("bcmr copy -V fixture:clip.mov second:delivered")
        live = self.wait_for(lambda value: "Verifying BLAKE3" in value)
        self.assertIn("Finalizing", live)
        self.assertIn("128 KiB", live)
        self.assertIn("SSH", live)
        self.assertNotIn("verified", live)
        self.assertNotIn("ETA", live)
        self.assertFalse(target.exists())
        history = self.finish("verified")
        self.assertNotIn("Finalizing", history)
        self.assertNotIn("Verifying", history)
        self.assertEqual(history.count("BLAKE3 verified"), 1)
        self.assertEqual(target.read_bytes(), source.read_bytes())

    def test_delayed_discovery_and_handshake_do_not_guess_the_backend(self):
        marker = self.root / "first-probe"
        fixture.inject_transport_before_exec(self, """
import time
if not os.path.exists(%r):
    open(%r, "w").close()
    time.sleep(1.25)
if words[:2] == ["bcmr", "serve"]:
    time.sleep(1.25)
""" % (str(marker), str(marker)))
        (self.local / "clip.mov").write_bytes(os.urandom(128 * 1024))
        self.send("bcmr copy -V --direct=ssh --bandwidth-limit=96KiB clip.mov fixture:target")
        for stage in ("Preparing transfer", "Connecting"):
            active = self.wait_for(lambda value: stage in value)
            self.assertNotIn("SSH (serve)", active)
            self.assertNotIn("%", active)
        self.wait_for(lambda value: "Uploading" in value and "SSH (serve)" in value)
        history = self.finish("verified")
        self.assertNotIn("Preparing transfer", history)
        self.assertNotIn("Connecting", history)
        self.assertEqual(history.count("✓ Uploaded 1 file"), 1)

    def test_narrow_remote_receipts_keep_the_actual_route(self):
        self.resize(38, 10)
        folder = self.home / "film"
        folder.mkdir()
        for index in range(4):
            (folder / f"山间清晨{index}.mov").write_bytes(os.urandom(120 * 1024))
        self.send("bcmr copy -rV -P4 --bandwidth-limit=320KiB legacy:film archive/")
        live = self.wait_for(lambda value: "4 active" in value and "SSH (fallback)" in value)
        self.assertIn("ETA ", live)
        self.assertIn("山间清晨", live)
        history = self.finish("Downloaded · SSH · verified")
        self.assertEqual(history.count("✓ Downloaded"), 1)
        self.send("bcmr copy -V --direct=ssh fixture:film/山间清晨0.mov exports/")
        history = self.finish("Downloaded · SSH/serve · verified")
        self.assertEqual(history.count("✓ Downloaded"), 2)
        for path in folder.iterdir():
            self.assertEqual((self.local / "archive/film" / path.name).read_bytes(), path.read_bytes())
        name = "山间清晨0.mov"
        self.assertEqual((self.local / "exports" / name).read_bytes(), (folder / name).read_bytes())

    def test_loopback_direct_and_ssh_fallback(self):
        for backend, host, option in (("Direct", "fixture", "--direct=direct"),
                                      ("SSH (fallback)", "legacy", "")):
            with self.subTest(backend=backend):
                folder = self.home / host
                folder.mkdir()
                for index in range(3):
                    (folder / f"镜头{index}.mov").write_bytes(os.urandom(144 * 1024))
                self.send(f"bcmr copy -rV -P3 {option} --bandwidth-limit=216KiB {host}:{host} archive/")
                self.wait_for(lambda value: f"{backend} · 3 active" in value)
                history = self.finish("verified")
                self.assertIn(backend, history.split("❯ bcmr copy")[-1])
                for path in folder.iterdir():
                    target = self.local / "archive" / host / path.name
                    self.assertEqual(target.read_bytes(), path.read_bytes())


if __name__ == "__main__":
    unittest.main(verbosity=2)
