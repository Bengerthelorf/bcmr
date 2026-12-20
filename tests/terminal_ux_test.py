#!/usr/bin/env python3
"""Real PTY regressions for shell-friendly progress and honest summaries."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time
import unittest

BCMR = str(Path(os.environ.get("BCMR", "target/debug/bcmr")).resolve())


def foreground():
    os.setsid()
    fcntl.ioctl(1, termios.TIOCSCTTY, 0)


def screen_text(data, width):
    # The inline renderer uses only relative cursor moves and per-line clearing.
    # Model those controls, including deferred terminal line wrapping.
    rows = [[]]
    row = col = 0
    text = data.decode("utf-8", errors="replace")
    tokens = re.split(r"(\x1b\[[0-?]*[ -/]*[@-~])", text)
    for token in tokens:
        if token.startswith("\x1b["):
            match = re.fullmatch(r"\x1b\[(\d*)([AGKJ])", token)
            if not match:
                continue
            count = int(match[1] or "1")
            if match[2] == "A":
                row = max(0, row - count)
            elif match[2] == "G":
                col = max(0, count - 1)
            elif match[2] == "J":
                rows[row] = rows[row][:col]
                del rows[row + 1:]
            elif match[2] == "K":
                rows[row] = [] if count == 2 else rows[row][:col]
            continue
        for char in token:
            if char == "\r":
                col = 0
            elif char == "\n":
                row += 1
            elif char >= " ":
                if col >= width:
                    row += 1
                    col = 0
                while len(rows) <= row:
                    rows.append([])
                while len(rows[row]) <= col:
                    rows[row].append(" ")
                rows[row][col] = char
                col += 1
            while len(rows) <= row:
                rows.append([])
    return ["".join(line).rstrip() for line in rows]


@unittest.skipUnless(os.name == "posix", "requires a POSIX pseudo-terminal")
class TerminalUxTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="bcmr-terminal-ux-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.env = dict(os.environ, HOME=str(self.root),
                        XDG_CONFIG_HOME=str(self.root / "config"),
                        TERM="xterm-ghostty", TERM_PROGRAM="ghostty")
        for key in ("NO_COLOR", "BCMR_CONFIG", "BCMR_PROFILE"):
            self.env.pop(key, None)

    def terminal(self, *args, width=100, height=40, interrupt_after=None, resize=None,
                 terminate=False, redirect_input=False):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        os.write(slave, b"SHELL_HISTORY_SENTINEL\n$ bcmr command\n")
        previous = termios.tcgetattr(slave)
        process = subprocess.Popen([BCMR, *map(str, args)], cwd=self.root, env=self.env,
                                   stdin=subprocess.DEVNULL if redirect_input else slave,
                                   stdout=slave, stderr=slave, preexec_fn=foreground)
        data = bytearray()
        try:
            started = time.monotonic()
            interrupted = False
            resized = False
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                if resize and not resized and b"Copying" in data:
                    new_width, new_height = resize
                    fcntl.ioctl(slave, termios.TIOCSWINSZ,
                                struct.pack("HHHH", new_height, new_width, 0, 0))
                    resized = True
                if interrupt_after is not None and not interrupted and time.monotonic() - started >= interrupt_after:
                    if terminate:
                        process.terminate()
                    else:
                        os.write(master, b"\x03")
                    interrupted = True
                if select.select([master], [], [], 0.1)[0]:
                    try:
                        chunk = os.read(master, 65536)
                    except OSError as error:
                        if error.errno == errno.EIO:
                            break
                        raise
                    if not chunk:
                        break
                    data.extend(chunk)
                elif process.poll() is not None:
                    break
            process.wait(timeout=2)
            select.select([slave], [], [], 0)
            self.assertEqual(termios.tcgetattr(master), previous, "terminal input mode was not restored")
            for control in (b"\x1b[?1049", b"\x1b[?25", b"\x1b[2J", b"\x1b[3J", b"\x1b[1;1H"):
                self.assertNotIn(control, data, "inline progress must preserve the main screen and cursor")
            return process.wait(), bytes(data)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(slave)
            os.close(master)

    def test_live_progress_is_cell_bounded_and_keeps_file_extensions(self):
        name = "归档_🌱_" + "中文" * 18 + "_样本.csv"
        source = self.root / name
        source.write_bytes(b"a" * 128 * 1024)
        for mode in ("tui", "inline"):
            with self.subTest(mode=mode):
                rc, output = self.terminal("copy", "--progress=" + mode, "--reflink=disable",
                                           "--bandwidth-limit=128KiB/s", source, mode, width=55, height=10)
                self.assertEqual(rc, 0, output[-700:])
                text = output.decode()
                self.assertIn("…", text)
                self.assertIn(".csv", text)
                self.assertRegex(text, r"\b[1-9]\d?%")
                self.assertIn("KiB/s", text)

    def test_resize_to_compact_during_tui_keeps_the_main_screen(self):
        source = self.root / "resize"
        source.write_bytes(b"a" * 128 * 1024)
        rc, output = self.terminal("copy", "--progress=tui", "--bandwidth-limit=128KiB/s",
                                   source, "copied", resize=(24, 3))
        self.assertEqual(rc, 0, output[-800:])
        self.assertGreater(output.count(b"Copying"), 1)
        self.assertIn(b"Copied", output)
        self.assertNotIn(b"Done:", output)

    def test_untrusted_names_cannot_execute_terminal_controls_or_forge_new_rows(self):
        name = "unsafe\x1b[2J\nforged\u202etxt"
        source = self.root / name
        source.write_bytes(b"a" * 128 * 1024)
        rc, output = self.terminal("copy", "--progress=inline", "--bandwidth-limit=128KiB/s",
                                   source, "copied")
        self.assertEqual(rc, 0, output[-700:])
        self.assertNotIn(b"\x1b[2J", output)
        self.assertNotIn("\u202e", output.decode())
        self.assertIn(r"\nforged", output.decode())
        for flags in (["-v", "--progress=plain"], ["--dry-run"], ["--verbose", "--progress=off"]):
            with self.subTest(flags=flags):
                result = subprocess.run([BCMR, "copy", *flags, name, "test-" + flags[0]],
                                        cwd=self.root, env=self.env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result)
                text = result.stdout + result.stderr
                self.assertNotIn("\x1b", text)
                self.assertNotIn("\nforged", text)
                self.assertNotIn("\u202e", text)
        result = subprocess.run([BCMR, "copy", "--json", "--dry-run", name, "plan"],
                                cwd=self.root, env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result)
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertTrue(any(row.get("path", "").endswith(name) for row in rows))

    def test_plain_short_operations_use_a_single_unstyled_summary(self):
        source = self.root / "data"
        source.write_bytes(b"abc")
        rc, data = self.terminal("copy", "--progress=plain", "-V", source, "target")
        self.assertEqual(rc, 0, data)
        self.assertNotIn(b"\x1b", data)
        lines = data.decode().splitlines()[2:]
        self.assertEqual(len(lines), 1)
        self.assertIn("verified", lines[0])
        self.assertIn("1 item", lines[0])
        self.assertNotIn(" in 0.0s", lines[0])

    def test_plain_preview_and_forced_modes_on_dumb_terminals_are_escape_free(self):
        source = self.root / "source"
        source.write_bytes(b"x" * 64 * 1024)
        rc, data = self.terminal("copy", "-n", "--progress=plain", source, "target")
        self.assertEqual(rc, 0, data)
        self.assertIn(b"ADD", data)
        self.assertNotIn(b"\x1b", data)
        self.assertFalse((self.root / "target").exists())
        for mode in ("auto", "inline", "tui"):
            with self.subTest(mode=mode):
                self.env["TERM"] = "dumb"
                rc, data = self.terminal("copy", "--progress=" + mode, "--bandwidth-limit=96KiB",
                                         source, mode)
                self.assertEqual(rc, 0, data)
                self.assertNotIn(b"\x1b", data)
                self.assertEqual(data.count(b"Done:"), 1)

    def test_no_color_keeps_motion_and_json_never_uses_it(self):
        source = self.root / "movie"
        source.write_bytes(os.urandom(96 * 1024))
        self.env["NO_COLOR"] = "1"
        rc, data = self.terminal("copy", "--progress=inline", "--bandwidth-limit=96KiB",
                                 source, "inline")
        self.assertEqual(rc, 0, data)
        self.assertIn(b"Copying", data)
        self.assertNotRegex(data, rb"\x1b\[[0-9;]*m")
        self.assertIn("✓ Copied", screen_text(data, 100)[2])
        self.env.pop("NO_COLOR")
        rc, data = self.terminal("--json", "copy", "--progress=tui", "-Vq", source, "json")
        self.assertEqual(rc, 0, data)
        self.assertNotIn(b"\x1b", data)
        self.assertTrue(data.endswith(b"\n"))
        events = [json.loads(line) for line in data[:-1].split(b"\n")[2:]]
        self.assertEqual([event["type"] for event in events].count("result"), 1)
        self.assertTrue(events[-1]["verified"])

    def test_light_terminal_defaults_and_explicit_theme(self):
        source = self.root / "movie"
        source.write_bytes(os.urandom(96 * 1024))
        self.env.update(COLORFGBG="0;default;15", COLORTERM="truecolor")
        rc, data = self.terminal("copy", "--bandwidth-limit=96KiB", source, "light")
        self.assertEqual(rc, 0, data)
        self.assertIn(b"\x1b[38;2;104;65;174m", data)
        self.assertIn(b"\x1b[38;2;21;114;86m", data)
        self.assertNotIn(b"\x1b[38;2;187;166;255m", data)
        theme = self.root / "custom.toml"
        theme.write_text('[progress.theme]\ntitle_color = "#2359AB"\n')
        rc, data = self.terminal("--config", theme, "copy", "--bandwidth-limit=96KiB",
                                 source, "custom")
        self.assertEqual(rc, 0, data)
        self.assertIn(b"\x1b[38;2;35;89;171m", data)
        self.assertNotIn(b"\x1b[38;2;104;65;174m", data)

    def test_verbose_does_not_reenable_disabled_progress(self):
        config = self.root / "quiet.toml"
        config.write_text('[progress]\nstyle = "off"\n')
        source = self.root / "verbose-source"
        source.write_bytes(b"payload")
        rc, output = self.terminal("--config", config, "copy", "-v", source, "off")
        self.assertEqual(rc, 0, output)
        self.assertIn(b"verbose-source", output)
        self.assertNotIn(b"Done:", output)
        self.assertNotIn(b"Copied", output)
        rc, output = self.terminal("--config", config, "copy", "--progress=plain", source, "plain")
        self.assertEqual(rc, 0, output)
        self.assertEqual(output.count(b"Done:"), 1)

    def test_directory_only_and_reused_content_have_distinct_receipts(self):
        (self.root / "empty/nested").mkdir(parents=True)
        rc, output = self.terminal("copy", "-rV", "empty", "new")
        self.assertEqual(rc, 0, output)
        self.assertIn("✓ Prepared 2 directories", screen_text(output, 100)[2])
        self.assertNotIn(b"verified", output)
        rc, output = self.terminal("copy", "-rV", "--progress=plain", "empty", "other")
        self.assertEqual(rc, 0, output)
        self.assertIn(b"2 directories prepared", output)
        self.assertNotIn(b"verified", output)
        for name in ("source", "target"):
            (self.root / name).write_text("same")
        rc, output = self.terminal("copy", "--resume", "-V", "source", "target", width=38)
        self.assertEqual(rc, 0, output)
        self.assertIn("✓ Reused 1 file", screen_text(output, 38)[2])
        self.assertIn(b"verified", output)

    def test_one_fan_out_summary_only_after_all_destinations(self):
        source = self.root / "movie"
        source.write_bytes(os.urandom(4096))
        rc, data = self.terminal("copy", "-V", source, "--to", "a", "--to", "b")
        self.assertEqual(rc, 0, data)
        self.assertEqual(data.count(b"Copied"), 1)
        self.assertIn(b"2 targets", data)
        rc, data = self.terminal("move", "-V", source, "--to", "c", "--to", "b")
        self.assertNotEqual(rc, 0, data)
        self.assertNotIn(b"verified", data)
        self.assertNotIn(b"Moved", data)
        self.assertNotIn(b"Done:", data)
        self.assertIn(b"sources preserved", data)
        self.assertEqual((self.root / "c").read_bytes(), source.read_bytes())

    def test_auto_progress_stays_below_command_without_switching_screens(self):
        source = self.root / "payload"
        source.write_bytes(b"a" * 128 * 1024)
        rc, output = self.terminal("copy", "--bandwidth-limit=128KiB/s", source, "copied")
        self.assertEqual(rc, 0, output)
        for control in (b"\x1b[?1049h", b"\x1b[2J", b"\x1b[1;1H"):
            self.assertFalse(control in output, "auto progress must preserve the main terminal screen")
        screen = screen_text(output, 100)
        self.assertEqual(screen[:2], ["SHELL_HISTORY_SENTINEL", "$ bcmr command"])
        self.assertEqual(len([line for line in screen[2:] if line]), 1)
        self.assertIn("✓ Copied 1 file", screen[2])

    def test_explicit_inline_refresh_does_not_overwrite_shell_history(self):
        source = self.root / "payload"
        source.write_bytes(b"a" * 128 * 1024)
        rc, output = self.terminal("copy", "--progress=inline", "--bandwidth-limit=128KiB/s",
                                   source, "copied")
        self.assertEqual(rc, 0, output)
        self.assertEqual(screen_text(output, 100)[:2],
                         ["SHELL_HISTORY_SENTINEL", "$ bcmr command"])

    @unittest.skipIf(hasattr(os, "geteuid") and os.geteuid() == 0,
                     "requires a non-root user for a mode-bit permission failure")
    def test_plain_error_has_no_success_summary(self):
        source = self.root / "source"
        source.write_text("payload")
        protected = self.root / "protected"
        protected.mkdir()
        protected.chmod(0o500)
        self.addCleanup(protected.chmod, 0o700)
        result = subprocess.run([BCMR, "copy", "--progress=plain", str(source), str(protected / "out")],
                                cwd=self.root, env=self.env, capture_output=True,
                                text=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("Done:", result.stdout)

    def test_plain_failure_keeps_one_summary_and_reports_observed_state(self):
        source = self.root / "source"
        target = self.root / "target"
        source.write_bytes(b"original")
        target.write_bytes(b"existing")
        result = subprocess.run([BCMR, "copy", "-V", "--progress=plain", source, target],
                                cwd=self.root, env=self.env, capture_output=True,
                                text=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(result.stdout.splitlines()), 1)
        self.assertIn("Stopped:", result.stdout)
        self.assertIn("Source kept. Original destination still present.", result.stdout)
        self.assertIn("already exists", result.stderr)
        self.assertNotIn("\x1b", result.stdout + result.stderr)
        self.assertNotIn("verified", result.stdout)
        self.assertEqual(target.read_bytes(), b"existing")

    def test_explicit_tui_interrupt_cleans_stages_and_never_claims_done(self):
        source = self.root / "payload"
        source.write_bytes(b"a" * 512 * 1024)
        rc, output = self.terminal("copy", "--progress=tui", "--bandwidth-limit=64KiB/s",
                                   source, "copied", interrupt_after=0.4)
        self.assertEqual(rc, 130, output[-1000:])
        self.assertIn(b"Cancelled", output)
        self.assertIn(b"Source kept.", output)
        self.assertNotIn(b"Copied", output)
        self.assertFalse((self.root / "copied").exists())
        self.assertEqual(list(self.root.glob(".bcmr*")), [])

    def test_sigterm_restores_tui_and_cleans_local_stage(self):
        source = self.root / "payload"
        source.write_bytes(b"a" * 512 * 1024)
        rc, output = self.terminal("copy", "--progress=tui", "--reflink=disable",
                                   "--bandwidth-limit=64KiB/s", source, "copied",
                                   interrupt_after=0.4, terminate=True)
        self.assertEqual(rc, 143, output[-1000:])
        self.assertIn(b"Cancelled", output)
        self.assertNotIn(b"Copied", output)
        self.assertTrue(source.exists())
        self.assertFalse((self.root / "copied").exists())
        self.assertEqual(list(self.root.glob(".bcmr*")), [])

    def test_sigterm_while_awaiting_confirmation_keeps_source(self):
        source = self.root / "payload"
        source.write_text("keep this file")
        for flags, prompt in [((), b"proceed?"), (("-i",), b"Remove file")]:
            with self.subTest(flags=flags):
                rc, output = self.terminal("remove", "--progress=plain", *flags,
                                           source, interrupt_after=0.4, terminate=True)
                self.assertEqual(rc, 143, output[-1000:])
                self.assertIn(prompt, output)
                self.assertEqual(source.read_text(), "keep this file")

    def test_fast_commands_do_not_paint_a_live_frame(self):
        source = self.root / "payload"
        source.write_text("payload")
        for mode in ("auto", "tui", "inline"):
            with self.subTest(mode=mode):
                rc, output = self.terminal("copy", "-V", "--progress=" + mode, source, mode)
                self.assertEqual(rc, 0, output[-1000:])
                self.assertNotIn(b"Copying", output)
                self.assertNotRegex(output, rb"\x1b\[[0-9;]*[AJK]")
                self.assertIn(b"Copied", output)
                self.assertIn(b"BLAKE3 verified", output)

    def test_tui_remains_inline_with_redirected_input(self):
        source = self.root / "source"
        source.write_bytes(b"a" * 64 * 1024)
        rc, output = self.terminal("copy", "--progress=tui", "--bandwidth-limit=128KiB",
                                   source, "copied", redirect_input=True)
        self.assertEqual(rc, 0, output)
        self.assertNotIn(b"\x1b[?1049h", output)
        self.assertIn(b"Copying", output)
        self.assertIn(b"Copied", output)

    def test_ctrl_z_keeps_input_then_resumes_in_foreground(self):
        source = self.root / "source"
        source.write_bytes(b"z" * 128 * 1024)
        master, slave = pty.openpty()
        self.addCleanup(os.close, slave)
        self.addCleanup(os.close, master)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        previous = termios.tcgetattr(slave)
        process = subprocess.Popen([BCMR, "copy", "--progress=tui", "--reflink=disable",
                                    "--bandwidth-limit=96KiB", source, "copied"],
                                   cwd=self.root, env=self.env, stdin=slave, stdout=slave,
                                   stderr=slave, preexec_fn=foreground)
        data = bytearray()
        sent = resumed = False
        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if select.select([master], [], [], 0.02)[0]:
                    try:
                        chunk = os.read(master, 65536)
                    except OSError as error:
                        if error.errno == errno.EIO:
                            break
                        raise
                    if not chunk:
                        break
                    data.extend(chunk)
                elif process.poll() is not None:
                    break
                if not sent and b"Copying" in data:
                    select.select([slave], [], [], 0)
                    self.assertEqual(termios.tcgetattr(slave), previous)
                    os.write(master, b"\x1a")
                    sent = True
                if sent and not resumed:
                    child, status = os.waitpid(process.pid, os.WNOHANG | os.WUNTRACED)
                    if child:
                        self.assertTrue(os.WIFSTOPPED(status), data[-400:])
                        select.select([slave], [], [], 0)
                        self.assertEqual(termios.tcgetattr(slave), previous)
                        process.send_signal(signal.SIGCONT)
                        resumed = True
            self.assertTrue(resumed, data[-400:])
            self.assertEqual(process.wait(timeout=2), 0)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
        self.assertNotIn(b"\x1b[?1049", data)
        self.assertIn(b"Copied", data)
        self.assertGreater(data.count(b"Copying"), 1)
        self.assertEqual((self.root / "copied").read_bytes(), source.read_bytes())

    def test_narrow_terminal_uses_plain_without_cursor_controls(self):
        source = self.root / "payload"
        source.write_text("payload")
        rc, output = self.terminal("copy", source, "copied", width=25, height=3)
        self.assertEqual(rc, 0, output)
        self.assertNotIn(b"\x1b", output)

    def test_verbose_output_stays_in_scrollback_without_live_cursor_moves(self):
        tree = self.root / "tree"
        tree.mkdir()
        for name in ("first.txt", "second.txt"):
            (tree / name).write_text("payload")
        for operation in ("copy", "move", "remove"):
            with self.subTest(operation=operation):
                selected = self.root / operation
                subprocess.run(["cp", "-R", str(tree), str(selected)], check=True)
                args = [operation, "-rv"]
                if operation == "remove":
                    args += ["-y", selected]
                elif operation == "move":
                    destination = self.root / "move-out"
                    destination.mkdir()
                    args += [selected / "first.txt", selected / "second.txt", destination]
                else:
                    args += [selected, str(self.root / (operation + "-out"))]
                rc, output = self.terminal(*args)
                self.assertEqual(rc, 0, output[-1000:])
                self.assertNotIn(b"\x1b[3A", output)
                for name in (b"first.txt", b"second.txt"):
                    self.assertIn(name, output)

    def test_remove_plain_summary_reports_items_even_for_empty_directories(self):
        directory = self.root / "empty"
        directory.mkdir()
        result = subprocess.run([BCMR, "remove", "-ry", "--progress=plain", str(directory)],
                                cwd=self.root, env=self.env, capture_output=True,
                                text=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertRegex(result.stdout, r"1 (?:item|director)")

    def test_quiet_wins_over_verbose_for_all_three_operations(self):
        for operation in ("copy", "move", "remove"):
            with self.subTest(operation=operation):
                source = self.root / (operation + "-source")
                source.write_text("payload")
                args = [operation, "-qv", str(source)]
                if operation == "remove":
                    args.append("-y")
                else:
                    args.append(str(self.root / (operation + "-target")))
                result = subprocess.run([BCMR, *args], cwd=self.root, env=self.env,
                                        capture_output=True, text=True, timeout=5)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout + result.stderr, "")


if __name__ == "__main__":
    unittest.main(verbosity=2)
