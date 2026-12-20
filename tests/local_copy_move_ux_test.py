#!/usr/bin/env python3
"""Everyday local copy/move contracts against the real CLI and filesystem.

Run with BCMR=/absolute/path/to/bcmr python3 tests/local_copy_move_ux_test.py.
"""
import errno
import json
import os
import select
import subprocess
import time
import unittest

import star_copy_test as fixture


@unittest.skipUnless(os.name == "posix", "requires POSIX filesystem links")
class LocalCopyMoveUxTests(unittest.TestCase):
    setUp = fixture.SourceStarTests.setUp
    put = fixture.SourceStarTests.put
    run_bcmr = fixture.SourceStarTests.run_bcmr
    assert_ok = fixture.SourceStarTests.assert_ok
    assert_files = fixture.SourceStarTests.assert_files

    def answer_overwrite(self, *args, before_answer=None, answer=b"y\n"):
        master, slave = os.openpty()
        try:
            with subprocess.Popen([fixture.BCMR, *args, "--progress=off"], stdin=slave,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                  env=self.env, cwd=self.local) as proc:
                try:
                    output = b""
                    deadline = time.monotonic() + 12
                    while b"[y/N]" not in output:
                        remaining = deadline - time.monotonic()
                        self.assertGreater(remaining, 0, output)
                        self.assertTrue(select.select([proc.stdout], [], [], remaining)[0], output)
                        chunk = os.read(proc.stdout.fileno(), 8192)
                        self.assertTrue(chunk, output)
                        output += chunk
                    if before_answer:
                        before_answer()
                    os.write(master, answer)
                    self.assertNotEqual(proc.wait(timeout=12), 0, output)
                    return output + proc.stdout.read()
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(slave)
            os.close(master)

    def test_overwrite_approval_does_not_transfer_to_a_replacement(self):
        for op in ("copy", "move"):
            for route in ("local", "download", "upload", "relay"):
                with self.subTest(op=op, route=route):
                    incoming = route in ("download", "relay")
                    outgoing = route in ("upload", "relay")
                    name = f"{op}-{route}"
                    src = self.put(self.home if incoming else self.local, name, "source")
                    dst = self.put(self.second if outgoing else self.dest, name, "old bytes")
                    other = self.put(dst.parent, "other-" + name, "new bytes")
                    self.answer_overwrite(op, "-f", f"fixture:{src}" if incoming else src,
                                          f"second:{dst}" if outgoing else dst,
                                          before_answer=lambda: other.replace(dst))
                    self.assertEqual(src.read_text(), "source")
                    self.assertEqual(dst.read_text(), "new bytes")

    def test_approval_also_checks_unoccupied_destinations_before_the_first_write(self):
        for op in ("copy", "move"):
            with self.subTest(op=op):
                first = self.put(self.local, op + "-one", "first")
                second = self.put(self.local, op + "-two", "second")
                old = self.put(self.dest, first.name, "original")
                new = self.dest / second.name
                self.answer_overwrite(op, "-f", first, second, self.dest,
                                      before_answer=lambda: new.write_text("independent"))
                self.assertEqual(first.read_text(), "first")
                self.assertEqual(second.read_text(), "second")
                self.assertEqual(old.read_text(), "original")
                self.assertEqual(new.read_text(), "independent")

    def test_overwrite_confirmation_does_not_authorize_a_new_source(self):
        for operation in ("copy", "move"):
            for remote in (False, True):
                with self.subTest(operation=operation, remote=remote):
                    name = f"{operation}-source-{remote}"
                    source = self.put(self.local, name, "selected")
                    replacement = self.put(self.local, "other-" + name, "switched")
                    target = self.put(self.home if remote else self.dest, name, "original")
                    destination = f"fixture:{target}" if remote else target
                    self.answer_overwrite(operation, "-f", source, destination,
                                          before_answer=lambda: replacement.replace(source))
                    self.assertEqual(source.read_text(), "switched")
                    self.assertEqual(target.read_text(), "original")

    def test_source_changes_before_publication_are_not_verified(self):
        for change in ("replace", "rewrite", "grow", "vanish"):
            with self.subTest(change=change):
                source = self.local / change
                target = self.dest / change
                source.write_bytes(b"a" * 256 * 1024)
                os.utime(source, (1_500_000_000, 1_500_000_000))
                target.write_bytes(b"original")
                args = [fixture.BCMR, "--json", "copy", "-fyV", "--bandwidth-limit=192KiB",
                        source, target]
                with subprocess.Popen(args, cwd=self.local, env=self.env, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True) as child:
                    try:
                        changed = False
                        records = []
                        for line in child.stdout:
                            record = json.loads(line)
                            records.append(record)
                            if (not changed and record["type"] == "progress"
                                    and 0 < record["bytes_done"] < record["bytes_total"]):
                                if change in ("replace", "vanish"):
                                    source.rename(self.local / (change + ".saved"))
                                if change in ("replace", "rewrite"):
                                    source.write_bytes(b"b" * 256 * 1024)
                                    os.utime(source, (1_500_000_000, 1_500_000_000))
                                elif change == "grow":
                                    with source.open("ab") as stream:
                                        stream.write(b"x")
                                changed = True
                        self.assertTrue(changed, records)
                        self.assertEqual(child.wait(timeout=5), 2, records[-1])
                        self.assertEqual(child.stderr.read(), "")
                    finally:
                        if child.poll() is None:
                            child.kill()
                self.assertEqual(records[-1]["type"], "result")
                self.assertEqual(records[-1]["error_kind"], "source_changed")
                self.assertNotIn("verified", records[-1])
                self.assertEqual(records[-1]["file_state"], {
                    "source": "absent" if change == "vanish" else "unconfirmed",
                    "destination": "matches_initial"})
                self.assertEqual(target.read_bytes(), b"original")
                self.assertEqual(list(target.parent.glob(".bcmr.stage.*")), [])

    def test_dangling_destination_is_not_silently_replaced(self):
        for op in ("copy", "move"):
            with self.subTest(op=op):
                source = self.put(self.local, op, "source")
                target = self.dest / (op + "-link")
                target.symlink_to("missing")
                prompt = self.answer_overwrite(op, "-f", source, target, answer=b"n\n")
                self.assertIn(os.fsencode(target.name), prompt)
                self.assertEqual(os.readlink(target), "missing")
                self.assertEqual(source.read_text(), "source")

    def test_moving_a_symlink_never_opens_its_fifo_referent(self):
        special = self.local / "pipe"
        os.mkfifo(special)
        link = self.local / "link"
        link.symlink_to(special)
        target = self.put(self.dest, "existing", "old")
        self.assert_ok(subprocess.run([fixture.BCMR, "move", "-fy", link, target],
                                      env=self.env, cwd=self.local, text=True,
                                      capture_output=True, timeout=5))
        self.assertFalse(link.is_symlink())
        self.assertTrue(special.is_fifo())
        self.assertEqual(os.readlink(target), str(special))

    def test_new_directories_respect_private_sources_umask_and_read_only_modes(self):
        source = self.local / "tree"
        self.put(source, "nested/file", "data")
        nested = source / "nested"
        for flags in (["-r"], ["-rfy"], ["-rp"], ["-rpfy", "--sync"]):
            preserve = "p" in flags[0]
            for mode, mask in [(0o700, 0o022), (0o750, 0o022), (0o755, 0o077),
                               (0o555, 0o022), (0o2750, 0o022)]:
                with self.subTest(flags=flags, mode=oct(mode), mask=oct(mask)):
                    target = self.dest / f"tree-{flags[0]}-{mode}"
                    nested.chmod(mode)
                    source.chmod(mode)
                    try:
                        result = subprocess.run([fixture.BCMR, "copy", *flags, source, target],
                                                env=self.env, cwd=self.local, umask=mask,
                                                timeout=10, capture_output=True, text=True)
                        self.assert_ok(result)
                        expected = mode & 0o777 & (0o777 if preserve else ~mask)
                        self.assertEqual((target / "nested/file").read_text(), "data")
                        for folder in (target, target / "nested"):
                            self.assertEqual(folder.stat().st_mode & 0o7777, expected)
                    finally:
                        for folder in (source, nested, target, target / "nested"):
                            if folder.is_dir():
                                folder.chmod(0o700)

    def test_directory_merge_preserves_existing_private_access_by_default(self):
        source = self.local / "tree"
        self.put(source, "nested/file", "private")
        source.chmod(0o755)
        (source / "nested").chmod(0o750)
        for op in ("copy", "move"):
            out = self.dest / op
            target = out / "tree"
            target.mkdir(parents=True, mode=0o700)
            self.assert_ok(self.run_bcmr(op, "-rfy", source, out))
            self.assertEqual(target.stat().st_mode & 0o777, 0o700)
            self.assertEqual((target / "nested").stat().st_mode & 0o007, 0)
            self.assertEqual((target / "nested/file").read_text(), "private")

    def test_local_permissions_do_not_expand_on_clone_stream_or_overwrite(self):
        source = self.put(self.local, "input", "private data")
        scenarios = [
            # source, existing destination, umask, preserve, final mode
            (0o600, None, 0o022, False, 0o600),
            (0o644, None, 0o077, False, 0o600),
            (0o644, 0o600, 0o022, False, 0o600),
            (0o640, 0o600, 0o022, True, 0o640),
            (0o6755, None, 0o022, True, 0o755),
        ]
        for mode in ("auto", "disable"):
            for index, (src_mode, previous, mask, preserve, desired) in enumerate(scenarios):
                with self.subTest(mode=mode, scenario=index):
                    source.chmod(src_mode)
                    target = self.dest / f"{mode}-{index}"
                    if previous is not None:
                        target.write_text("old data")
                        target.chmod(previous)
                    args = [fixture.BCMR, "copy", "--json", "-fyV", "--reflink=" + mode]
                    if preserve:
                        args.append("-p")
                    result = subprocess.run([*args, source, target], env=self.env,
                                            cwd=self.local, umask=mask, capture_output=True,
                                            text=True, timeout=10)
                    self.assert_ok(result)
                    self.assertEqual(target.read_bytes(), source.read_bytes())
                    self.assertEqual(target.stat().st_mode & 0o7777, desired)
                    self.assertEqual(list(self.dest.glob(".bcmr.*")), [])

    def test_target_volume_case_and_canonical_aliases_cannot_overwrite_move_sources(self):
        for first, second in [("REPORT", "report"), ("é.txt", "e\u0301.txt")]:
            probe = self.put(self.dest, first, "probe")
            aliased = (self.dest / second).exists()
            probe.unlink()
            for op in ("copy", "move"):
                with self.subTest(op=op, first=first, second=second, aliased=aliased):
                    a = self.put(self.local, "first/" + first, "never discard the first")
                    b = self.put(self.local, "second/" + second, "keep the second")
                    out = self.dest / (op + first)
                    # A missing parent must inherit the volume's name rules.
                    result = self.run_bcmr(op, "--json", "-fy", a, b, str(out) + "/")
                    if aliased:
                        self.assertNotEqual(result.returncode, 0, result)
                        self.assertFalse(out.exists())
                        self.assertEqual(a.read_text(), "never discard the first")
                        self.assertEqual(b.read_text(), "keep the second")
                        summary = json.loads(result.stdout.splitlines()[-1])
                        self.assertEqual(summary["error_kind"], "invalid_input")
                        self.assertEqual(summary["bytes_done"], 0)
                    else:
                        self.assert_ok(result)
                        self.assertEqual((out / first).read_text(), "never discard the first")
                        self.assertEqual((out / second).read_text(), "keep the second")

    def test_remote_force_does_not_resolve_an_ambiguous_destination_spelling(self):
        a = self.put(self.local, "first/REPORT", "one")
        b = self.put(self.local, "second/report", "two")
        for op in ("move", "copy"):
            result = self.run_bcmr(op, "-fy", a, b, "fixture:output/")
            self.assertNotEqual(result.returncode, 0, result)
            self.assertIn("collide", result.stderr)
            self.assertEqual(a.read_text(), "one")
            self.assertEqual(b.read_text(), "two")
        self.assertFalse((self.home / "output").exists())

    def test_failed_directory_metadata_does_not_replace_a_link_cycle(self):
        source = self.put(self.local, "source", "keep me")
        cycle = self.dest / "cycle"
        cycle.symlink_to("cycle")
        for op in ("copy", "move"):
            result = self.run_bcmr(op, "-fy", source, cycle)
            self.assertNotEqual(result.returncode, 0, result)
            self.assertEqual(os.readlink(cycle), "cycle")
            self.assertEqual(source.read_text(), "keep me")

    # Self-copy must not atomically replace the source or claim to have copied it.
    def test_copy_to_same_file_refuses_before_any_source_mutation(self):
        for options in (("-f", "-y"), ("-f",), ("--dry-run",)):
            with self.subTest(options=options):
                source = self.put(self.local, "source.txt", "keep this source")
                source.chmod(0o640)
                os.utime(source, ns=(1_600_000_000_000_000_000,) * 2)
                before = source.stat()
                result = self.run_bcmr("copy", *options, source, source)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("same file", result.stderr.lower())
                after = source.stat()
                self.assertEqual((after.st_ino, after.st_mode, after.st_mtime_ns),
                                 (before.st_ino, before.st_mode, before.st_mtime_ns))
                self.assertEqual(source.read_text(), "keep this source")

    # Different names for one inode are still the same file.
    def test_copy_to_hardlink_alias_refuses_without_breaking_the_link(self):
        source = self.put(self.local, "source.txt", "one inode")
        destination = self.dest / "alias.txt"
        os.link(source, destination)
        before = source.stat()
        result = self.run_bcmr("copy", "-f", "-y", source, destination)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("same file", result.stderr.lower())
        self.assertEqual(source.stat().st_ino, before.st_ino)
        self.assertEqual(destination.stat().st_ino, before.st_ino)
        self.assertEqual(source.read_text(), "one inode")

    # SSH aliases of this machine must not replace a source through its other name.
    def test_loopback_transfer_rejects_same_file_and_hardlink_before_mutation(self):
        for operation in ("copy", "move"):
            for direction in ("upload", "download"):
                for alias in ("same-path", "hardlink"):
                    with self.subTest(operation=operation, direction=direction, alias=alias):
                        case = f"{operation}-{direction}-{alias}"
                        source = self.put(self.local, case + "/source", "source bytes")
                        destination = source if alias == "same-path" else source.with_name("alias")
                        if alias == "hardlink":
                            os.link(source, destination)
                        before = source.stat()
                        selected = str(source)
                        target = str(destination)
                        if direction == "upload":
                            target = "fixture:" + target
                        else:
                            selected = "fixture:" + selected
                        result = self.run_bcmr(operation, "-f", "-y", selected, target)
                        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn("same file", result.stderr.lower())
                        self.assertEqual(source.stat().st_ino, before.st_ino)
                        self.assertEqual(destination.stat().st_ino, before.st_ino)
                        self.assertEqual(source.read_text(), "source bytes")

    def test_loopback_resume_rejects_same_file_before_treating_it_as_complete(self):
        for direction in ("upload", "download"):
            with self.subTest(direction=direction):
                source = self.put(self.local, direction + "-resume", "already complete")
                before = source.stat()
                selected = str(source)
                target = str(source)
                if direction == "upload":
                    target = "fixture:" + target
                else:
                    selected = "fixture:" + selected
                result = self.run_bcmr("copy", "--resume", selected, target)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("same file", result.stderr.lower())
                self.assertEqual(source.stat().st_ino, before.st_ino)
                self.assertEqual(source.read_text(), "already complete")

    # Every selected leaf must be checked before an earlier, distinct file is written.
    def test_recursive_loopback_alias_rejection_precedes_all_writes(self):
        for direction in ("upload", "download"):
            with self.subTest(direction=direction):
                source = self.local / (direction + "-source") / "tree"
                parent = self.home / (direction + "-destination")
                destination = parent / "tree"
                self.put(source, "a-first", "new bytes")
                alias_source = self.put(source, "z-alias", "same inode")
                old = self.put(destination, "a-first", "old bytes")
                alias_target = destination / "z-alias"
                os.link(alias_source, alias_target)
                before = (old.stat().st_ino, alias_source.stat().st_ino)
                selected = str(source)
                target = str(parent)
                if direction == "upload":
                    target = "fixture:" + target
                else:
                    selected = "fixture:" + selected
                result = self.run_bcmr("copy", "-r", "-f", "-y", selected, target)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("same file", result.stderr.lower())
                self.assertEqual(old.read_text(), "old bytes")
                self.assertEqual((old.stat().st_ino, alias_source.stat().st_ino), before)
                self.assertEqual(alias_target.stat().st_ino, before[1])

    def test_distinct_remote_file_with_identical_contents_is_not_a_self_copy(self):
        source = self.put(self.local, "same-name", "identical content")
        destination = self.put(self.second, "same-name", "identical content")
        source_inode = source.stat().st_ino
        self.assert_ok(self.run_bcmr("copy", "-f", "-y", source,
                                     "second:" + str(destination)))
        self.assertEqual(source.stat().st_ino, source_inode)
        self.assertEqual(destination.read_text(), "identical content")

    # Devices/inodes can coincide on different machines; the host proof is required.
    def test_identical_file_ids_in_a_different_boot_namespace_do_not_reject_copy(self):
        source = self.put(self.local, "payload", "new content")
        destination = self.put(self.second, "payload", "old content")
        self.env["UX_IDENTITY_SOURCE"] = str(source)
        transport = self.bin / "ssh"
        transport.write_text(transport.read_text().replace(
            "os.execv('/bin/sh',", """if host == 'second' and 'bcmr-relay-identity' in ' '.join(words):
    import subprocess
    response = subprocess.run(['/bin/sh', '-c', ' '.join(words)], capture_output=True)
    if response.returncode:
        sys.stderr.buffer.write(response.stderr)
        sys.exit(response.returncode)
    fields = response.stdout.split(b'\\0')
    assert len(fields) == 7
    source = os.environ['UX_IDENTITY_SOURCE']
    metadata = os.stat(source)
    fields[0] = fields[1] = os.fsencode(os.path.realpath(source))
    fields[2] = b'different-host-boot-uuid'
    fields[4] = fields[5] = f'{metadata.st_dev}:{metadata.st_ino}'.encode()
    sys.stdout.buffer.write(b'\\0'.join(fields))
    sys.exit(0)
os.execv('/bin/sh',""", 1))
        source_inode = source.stat().st_ino
        self.assert_ok(self.run_bcmr("copy", "-f", "-y", source,
                                     "second:" + str(destination)))
        self.assertEqual(source.stat().st_ino, source_inode)
        self.assertEqual(source.read_text(), "new content")
        self.assertEqual(destination.read_text(), "new content")

    def test_preserved_symlink_self_copy_refuses_without_replacing_the_link(self):
        source = self.local / "dangling"
        source.symlink_to("missing target")
        before = source.lstat()
        result = self.run_bcmr("copy", "--no-deref", "-f", "-y", source, source)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("same file", result.stderr.lower())
        self.assertEqual(source.lstat().st_ino, before.st_ino)
        self.assertEqual(os.readlink(source), "missing target")

    def test_loopback_preserved_symlink_self_copy_refuses_before_mutation(self):
        for direction in ("upload", "download"):
            with self.subTest(direction=direction):
                source = self.local / (direction + "-link")
                source.symlink_to("missing target")
                before = source.lstat().st_ino
                selected = str(source)
                target = str(source)
                if direction == "upload":
                    target = "fixture:" + target
                else:
                    selected = "fixture:" + selected
                result = self.run_bcmr("copy", "--no-deref", "-f", "-y", selected, target)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("same file", result.stderr.lower())
                self.assertEqual(source.lstat().st_ino, before)
                self.assertEqual(os.readlink(source), "missing target")

    def test_composite_copy_rejects_local_hardlink_alias_before_any_writes(self):
        source = self.put(self.local, "payload", "one inode")
        destination = self.dest / "payload"
        os.link(source, destination)
        self.put(self.home, "unrelated", "remote bytes")
        before = source.stat().st_ino
        result = self.run_bcmr("copy", "-f", "-y", "fixture:unrelated", source, self.dest)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("same file", result.stderr.lower())
        self.assertEqual(source.stat().st_ino, before)
        self.assertEqual(destination.stat().st_ino, before)
        self.assertFalse((self.dest / "unrelated").exists())
        self.assertEqual(source.read_text(), "one inode")

    def test_distinct_preserved_links_sharing_referent_copy_over_ssh_and_composite(self):
        referent = self.local / "shared-missing-referent"
        for route in ("upload", "download", "composite"):
            with self.subTest(route=route):
                source = self.local / (route + "-link")
                destination = self.dest / source.name
                source.symlink_to(referent)
                destination.symlink_to(referent)
                selected = str(source)
                target = str(destination)
                extra = []
                if route == "upload":
                    target = "fixture:" + target
                elif route == "download":
                    selected = "fixture:" + selected
                else:
                    self.put(self.home, "unrelated", "remote bytes")
                    extra = ["fixture:unrelated"]
                    target = str(self.dest)
                self.assert_ok(self.run_bcmr("copy", "--no-deref", "-f", "-y",
                                             selected, *extra, target))
                self.assertEqual(os.readlink(source), str(referent))
                self.assertEqual(os.readlink(destination), str(referent))
                self.assertFalse(referent.exists())

    # Two separate preserved links remain distinct objects, even with one target.
    def test_distinct_preserved_symlinks_to_one_target_can_be_copied(self):
        target = self.put(self.local, "target", "referent")
        source = self.local / "first-link"
        destination = self.dest / "second-link"
        source.symlink_to(target)
        destination.symlink_to(target)
        self.assert_ok(self.run_bcmr("copy", "--no-deref", "-f", "-y",
                                     source, destination))
        self.assertTrue(source.is_symlink())
        self.assertTrue(destination.is_symlink())
        self.assertEqual(os.readlink(destination), str(target))
        self.assertEqual(target.read_text(), "referent")

    def test_resume_content_match_still_applies_preserve_to_the_staged_file(self):
        for host in ("", "fixture:", "legacy:"):
            for index, data in enumerate(("", "same data")):
                with self.subTest(host=host, data=data):
                    source = self.put(self.local, "input", data)
                    source.chmod(0o640)
                    os.utime(source, (1_630_000_000, 1_630_000_000))
                    name = (host or "local").strip(":") + str(index)
                    target = self.put(self.home if host else self.dest, name, data)
                    target.chmod(0o600)
                    self.assert_ok(self.run_bcmr("copy", "--resume", "-pV", source, host + str(target)))
                    self.assertEqual(target.stat().st_mode & 0o777, 0o640)
                    self.assertEqual(int(target.stat().st_mtime), 1_630_000_000)
                    self.assertEqual(target.read_text(), data)

    def test_relative_destination_cannot_be_created_inside_current_source(self):
        self.put(self.local, "keep", "source")
        for flags, destination in [("-rn", "new"), ("-r", "new/child"), ("-rfy", "./new")]:
            with self.subTest(flags=flags):
                result = self.run_bcmr("copy", flags, ".", destination)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("into itself", result.stderr)
                self.assertFalse((self.local / "new").exists())

    def test_concurrent_forced_copy_cannot_choose_between_two_sources(self):
        left = self.put(self.local, "left/file", "left")
        right = self.put(self.local, "right/file", "right")
        for destination in (self.dest, "fixture:./"):
            for pair in [(left, right), (str(left.parent) + "/.", right),
                         (str(left.parent) + "/.", str(right.parent) + "/.")]:
                with self.subTest(destination=destination, pair=pair):
                    result = self.run_bcmr("copy", "-frVy", *pair, destination)
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertFalse((self.dest / "file").exists())
                    self.assertFalse((self.home / "file").exists())
        self.assertEqual(left.read_text(), "left")
        self.assertEqual(right.read_text(), "right")

    def test_compatible_contents_roots_can_still_be_merged(self):
        left = self.put(self.local, "left/shared/a", "left")
        right = self.put(self.local, "right/shared/b", "right")
        self.assert_ok(self.run_bcmr("copy", "-rV", str(left.parents[1]) + "/.",
                                     str(right.parents[1]) + "/.", self.dest))
        self.assert_files(self.dest, {"shared/a": "left", "shared/b": "right"})

    def test_recursive_upload_cannot_lossily_convert_raw_names(self):
        raw = os.fsencode(self.local) + b"/tree/invalid-\xff"
        (self.local / "tree").mkdir()
        try:
            with open(raw, "wb") as output:
                output.write(b"keep")
        except OSError as error:
            if error.errno == errno.EILSEQ:
                self.skipTest("filesystem rejects non-UTF-8 names")
            raise
        self.put(self.local, "tree/valid", "valid")
        result = self.run_bcmr("copy", "-r", self.local / "tree", "fixture:target")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("UTF-8", result.stderr)
        self.assertFalse((self.home / "target").exists())

    # Explicit '.' copies directory contents, including hidden names.
    def test_current_directory_contents_copy_to_existing_or_missing_destination(self):
        self.put(self.local, "visible.txt", "visible")
        self.put(self.local, ".hidden", "hidden")
        self.put(self.local, "nested/leaf.txt", "nested")
        expected = {"visible.txt": "visible", ".hidden": "hidden",
                    "nested/leaf.txt": "nested"}
        for source, existing in ((".", True), ("./", False)):
            with self.subTest(source=source, existing=existing):
                destination = self.dest / ("existing" if existing else "missing")
                if existing:
                    destination.mkdir()
                self.assert_ok(self.run_bcmr("copy", "-r", source, destination))
                self.assert_files(destination, expected)

    def test_explicit_directory_dot_copies_contents_without_extra_container(self):
        source = self.local / "tree"
        self.put(source, "leaf.txt", "contents")
        self.assert_ok(self.run_bcmr("copy", "-r", str(source) + "/.", self.dest))
        self.assert_files(self.dest, {"leaf.txt": "contents"})

    def test_plain_directory_trailing_slash_still_keeps_its_basename(self):
        source = self.local / "tree"
        self.put(source, "leaf.txt", "contents")
        self.assert_ok(self.run_bcmr("copy", "-r", str(source) + "/", self.dest))
        self.assert_files(self.dest, {"tree/leaf.txt": "contents"})

    # Upload and download must interpret an explicit final dot the same way.
    def test_remote_copy_explicit_dot_and_plain_slash_choose_the_same_targets(self):
        for direction in ("upload", "download"):
            for suffix in ("/.", "/"):
                with self.subTest(direction=direction, suffix=suffix):
                    case = direction + ("-dot" if suffix == "/." else "-slash")
                    source_base = self.local if direction == "upload" else self.home
                    target_base = self.home if direction == "upload" else self.dest
                    source = source_base / case / "tree"
                    destination = target_base / case / "out"
                    self.put(source, "leaf.txt", "contents")
                    destination.mkdir(parents=True)
                    selected = str(source) + suffix
                    target = str(destination)
                    if direction == "upload":
                        target = "fixture:" + target
                    else:
                        selected = "fixture:" + selected
                    self.assert_ok(self.run_bcmr("copy", "-r", selected, target))
                    wanted = "leaf.txt" if suffix == "/." else "tree/leaf.txt"
                    self.assert_files(destination, {wanted: "contents"})

    # Previewing an overwrite needs no force or confirmation and never mutates.
    def test_move_dry_run_previews_existing_target_without_requiring_force(self):
        for kind in ("file", "link"):
            with self.subTest(kind=kind):
                source = self.local / kind
                if kind == "file":
                    source.write_text("new bytes")
                else:
                    source.symlink_to("missing target")
                destination = self.put(self.dest, kind, "old bytes")
                before = (source.lstat().st_ino, destination.stat().st_ino)
                result = self.run_bcmr("move", "--dry-run", source, destination)
                self.assert_ok(result)
                self.assertIn("OVERWRITE", result.stdout)
                self.assertEqual((source.lstat().st_ino, destination.stat().st_ino), before)
                self.assertEqual(destination.read_text(), "old bytes")
                if kind == "file":
                    self.assertEqual(source.read_text(), "new bytes")
                else:
                    self.assertEqual(os.readlink(source), "missing target")


if __name__ == "__main__":
    unittest.main(verbosity=2)
