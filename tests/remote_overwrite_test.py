#!/usr/bin/env python3
"""Real CLI overwrite contracts with only SSH transport replaced.

BCMR=/absolute/path/to/bcmr python3 tests/remote_overwrite_test.py
"""
import os
import hashlib
import json
import shlex
import shutil
import subprocess
import unittest

import star_copy_test as fixture


@unittest.skipUnless(os.name == "posix", "requires POSIX filesystem and shell")
class RemoteOverwriteTests(unittest.TestCase):
    setUp = fixture.SourceStarTests.setUp
    put = fixture.SourceStarTests.put
    run_bcmr = fixture.SourceStarTests.run_bcmr
    assert_ok = fixture.SourceStarTests.assert_ok
    inject_transport_before_exec = fixture.inject_transport_before_exec

    MODES = ("local", "upload-serve", "upload-legacy", "download-serve", "download-legacy")

    def route(self, mode):
        source = self.put(self.home if mode.startswith("download") else self.local,
                          f"{mode}-source.txt", "new replacement bytes")
        destination = self.put(self.home if mode.startswith("upload") else self.dest,
                               f"{mode}-target.txt", "old destination bytes")
        host = "legacy" if mode.endswith("legacy") else "fixture"
        src_arg = f"{host}:{source}" if mode.startswith("download") else str(source)
        dst_arg = f"{host}:{destination}" if mode.startswith("upload") else str(destination)
        return source, destination, src_arg, dst_arg

    # A transfer must not replace an existing target unless explicitly authorized.
    def test_existing_target_without_force_is_rejected_and_preserved(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                source, destination, src, dst = self.route(mode)
                result = self.run_bcmr("copy", src, dst)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(destination.read_text(), "old destination bytes")
                self.assertEqual(source.read_text(), "new replacement bytes")

    # Force is propagated through both serve and legacy paths.
    def test_force_replaces_existing_target(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                _, destination, src, dst = self.route(mode)
                self.assert_ok(self.run_bcmr("copy", "-f", "-y", src, dst))
                self.assertEqual(destination.read_text(), "new replacement bytes")

    # Metadata/verification staging must retain ordinary parent creation rules.
    def test_single_file_preserve_or_verify_creates_missing_parents(self):
        for mode in self.MODES:
            for flag in ("-p", "-V"):
                with self.subTest(mode=mode, flag=flag):
                    source = self.put(self.home if mode.startswith("download") else self.local,
                                      f"{mode}-{flag[1:]}-source.txt", "nested publication bytes")
                    base = self.home if mode.startswith("upload") else self.dest
                    destination = base / f"{mode}-{flag[1:]}-missing" / "nested" / "payload.txt"
                    host = "legacy" if mode.endswith("legacy") else "fixture"
                    src = f"{host}:{source}" if mode.startswith("download") else source
                    dst = f"{host}:{destination}" if mode.startswith("upload") else destination
                    self.assert_ok(self.run_bcmr("copy", flag, src, dst))
                    self.assertEqual(destination.read_text(), "nested publication bytes")
                    self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    # Explicit -p takes precedence over the previous target's ordinary mode.
    def test_forced_preserve_uses_source_mode_on_all_routes(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                source, destination, src, dst = self.route(mode)
                source.chmod(0o751)
                destination.chmod(0o600)
                self.assert_ok(self.run_bcmr("copy", "-f", "-y", "-p", src, dst))
                self.assertEqual(destination.stat().st_mode & 0o777, 0o751)
                self.assertEqual(destination.read_text(), "new replacement bytes")

    # Explicit resume continues a valid prefix without additionally requiring -f.
    def test_resume_accepts_an_existing_valid_prefix_without_force(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                _, destination, src, dst = self.route(mode)
                destination.write_text("new replacement ")
                self.assert_ok(self.run_bcmr("copy", "-C", src, dst))
                self.assertEqual(destination.read_text(), "new replacement bytes")

    def test_failed_resumed_legacy_streams_do_not_extend_live_files(self):
        self.inject_transport_before_exec('''
import shlex
if len(words) == 1 and words[0].startswith('cat >> '):
    with open(shlex.split(words[0])[-1], 'ab') as stream:
        stream.write(sys.stdin.buffer.read(1))
    open('upload-cut', 'w').close()
    sys.exit(9)
if len(words) == 1 and words[0].startswith('tail -c +'):
    open('download-cut', 'w').close()
    os.write(1, b'b')
    sys.exit(9)
''')
        for direction in ('upload', 'download'):
            with self.subTest(direction=direction):
                _, destination, src, dst = self.route(direction + '-legacy')
                destination.write_text('new replacement ')
                entries = set(destination.parent.iterdir())
                result = self.run_bcmr('copy', '--resume', '-V', src, dst)
                self.assertNotEqual(result.returncode, 0, result)
                marker = self.home / (direction + '-cut')
                self.assertTrue(marker.is_file(), result)
                self.assertEqual(destination.read_text(), 'new replacement ')
                self.assertEqual(set(destination.parent.iterdir()) - {marker}, entries - {marker})

    def test_corrupt_serve_stage_is_rejected_after_prepare_before_commit(self):
        # Alter the stage only, after the server has produced a correct wire hash.
        self.inject_transport_before_exec('''
import glob
if len(words) == 1 and 'bcmr-upload-prepare ' in words[0] + ' ':
    for payload in glob.glob('.bcmr.upload.*/upload-serve-target.txt'):
        with open(payload, 'r+b') as stream:
            stream.write(b'X')
        open('stage-corrupted', 'w').close()
''')
        for resume in (True, False):
            with self.subTest(resume=resume):
                _, destination, src, dst = self.route('upload-serve')
                old = 'new replacement ' if resume else 'original content'
                destination.write_text(old)
                flags = ['--resume'] if resume else ['-f', '-y']
                result = self.run_bcmr('copy', '--json', '-V', *flags, src, dst)
                self.assertNotEqual(result.returncode, 0, result)
                marker = self.home / 'stage-corrupted'
                self.assertTrue(marker.exists(), result)
                marker.unlink()
                self.assertEqual(destination.read_text(), old)
                self.assertEqual(list(self.home.glob('.bcmr.upload.*')), [])
                events = [json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(events[-1]['type'], 'result')
                self.assertEqual(events[-1]['status'], 'error')
                self.assertIn('hash mismatch', events[-1]['error'])
                self.assertNotEqual(events[-1].get('verified'), True)
                self.assertEqual(events[-1]['items_done'], 0)
                self.assertEqual(result.stderr, '')

    def test_json_reports_resumed_upload_and_cached_bytes(self):
        for host in ('fixture', 'legacy'):
            with self.subTest(host=host):
                source = self.put(self.local, host + '-src', 'validated prefix and more')
                destination = self.put(self.home, host + '-dst', 'validated prefix')
                result = self.run_bcmr('copy', '--json', '--resume', '-V', source,
                                       f'{host}:{destination}')
                self.assert_ok(result)
                self.assertEqual(result.stderr, '')
                events = [json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(len([e for e in events if e['type'] == 'result']), 1)
                summary = events[-1]
                self.assertEqual(summary['bytes_skipped'], len('validated prefix'))
                self.assertEqual(summary['bytes_transferred'], len(' and more'))
                self.assertTrue(summary['verified'])
                self.assertEqual(summary['items_done'], 1)
                self.assertEqual(summary['items_total'], 1)
                if host == 'legacy':
                    self.assertIn('serve_unavailable', summary['fallback_reasons'])
                self.assertEqual(destination.read_bytes(), source.read_bytes())

    # A failed GET must discard its own stage, never delete the old destination.
    def test_failed_legacy_download_preserves_existing_target(self):
        source, destination, src, dst = self.route("download-legacy")
        injected = self.root / "cat-fault-triggered"
        self.inject_transport_before_exec('''
import shlex
if len(words) == 1 and shlex.split(words[0]) == ['cat', %r]:
    with open(%r, 'w') as marker:
        marker.write('connection interrupted during GET')
    os.execv('/bin/sh', ['sh', '-c', %r])
''' % (str(source), str(injected),
       "head -c 2 " + shlex.quote(str(source)) + "; printf 'fixture connection lost\\n' >&2; exit 9"))
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(injected.exists(), "GET transfer fault was not reached")
        self.assertTrue(destination.exists(), "failed GET deleted the old destination")
        self.assertEqual(destination.read_text(), "old destination bytes")

    # Cut only the SSH byte stream while a real server sends a large GET body.
    def test_failed_serve_download_preserves_existing_target(self):
        source, destination, src, dst = self.route("download-serve")
        source.write_bytes(os.urandom(1024 * 1024))
        self.inject_transport_before_exec('''
if words[:2] == ['bcmr', 'serve']:
    import subprocess
    child = subprocess.Popen(['/bin/sh', '-c', ' '.join(words)], stdout=subprocess.PIPE)
    remaining = 32768
    while remaining:
        chunk = os.read(child.stdout.fileno(), min(4096, remaining))
        if not chunk:
            break
        os.write(1, chunk)
        remaining -= len(chunk)
    child.kill()
    child.wait()
    sys.exit(9)
''')
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")

    def test_batch_creation_failure_cleans_up_every_owned_stage(self):
        root = self.local / "batch"
        for name in ["a", "b", "fail-this", "z"]:
            self.put(root, name, "source")
        marker = self.root / "failed-stage"
        self.inject_transport_before_exec('''
if any('bcmr-upload-create' in w and 'fail-this' in w for w in words):
    open(%r, 'w').close()
    sys.exit(1)
''' % str(marker))
        result = self.run_bcmr("copy", "-rV", "-P4", root, "fixture:batch")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(marker.exists())
        self.assertEqual(list((self.home / "batch").iterdir()), [])
        self.assertEqual(len(list(root.iterdir())), 4)

    def test_single_remote_inventory_across_approval_and_legacy_fallback(self):
        self.put(self.home, "tree/a", "delivered")
        marker = self.root / "inventory-count"
        self.inject_transport_before_exec('''
if any('find ' in w for w in words):
    with open(%r, 'a') as stream:
        stream.write('X')
''' % str(marker))
        self.assert_ok(self.run_bcmr("copy", "-rfy", "legacy:tree", self.dest))
        self.assertEqual(marker.read_text(), "X")
        self.assertEqual((self.dest / "tree/a").read_text(), "delivered")

    def test_overwrite_probe_keeps_quoted_names_and_rejects_truncated_results(self):
        src = self.put(self.local, "tree/a '雪\n-a", "new")
        self.put(self.local, "tree/b", "new")
        keep = self.put(self.home, "target/b", "keep")
        marker = self.root / "probe"
        self.inject_transport_before_exec('''
if any('bcmr-overwrite-probe' in word for word in words):
    open(%r, 'w').close()
    sys.stdout.write("n")
    sys.exit(0)
''' % str(marker))
        result = self.run_bcmr("copy", "-rfy", str(src.parent) + "/.", "fixture:target")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(marker.exists())
        self.assertEqual(keep.read_text(), "keep")
        self.assertFalse((self.home / "target" / src.name).exists())

    # The no-clobber contract must survive creation after an existence probe.
    def test_legacy_upload_target_created_during_connection_is_preserved(self):
        source = self.put(self.local, "race-source.txt", "incoming")
        destination = self.home / "race-target.txt"
        self.inject_transport_before_exec('''
if any('cat ' in word and '>' in word for word in words):
    with open(%r, 'w') as stream:
        stream.write('concurrent target')
''' % str(destination))
        result = self.run_bcmr("copy", source, f"legacy:{destination}")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "concurrent target")

    def install_failed_upload_cat(self):
        fault_bin = self.root / "fault-bin"
        fault_bin.mkdir()
        cat = fault_bin / "cat"
        cat.write_text("#!/bin/sh\n/bin/dd bs=1 count=2 2>/dev/null\nexit 9\n")
        cat.chmod(0o755)
        self.inject_transport_before_exec('''
if any('cat ' in word and '>' in word for word in words):
    os.environ['PATH'] = %r + os.pathsep + os.environ['PATH']
''' % str(fault_bin))

    # Failed PUT must never truncate an existing final file before committing.
    def test_failed_forced_legacy_upload_preserves_existing_target(self):
        _, destination, src, dst = self.route("upload-legacy")
        self.install_failed_upload_cat()
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    # An interrupted first PUT may leave a private stage, never a partial final.
    def test_failed_new_legacy_upload_leaves_no_visible_target(self):
        source = self.put(self.local, "new-source.txt", "complete upload payload")
        destination = self.home / "new-target.txt"
        self.install_failed_upload_cat()
        result = self.run_bcmr("copy", source, f"legacy:{destination}")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(destination.exists(), "failed PUT exposed a partial final file")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    # Truncate after the size snapshot, before opening the payload stream.
    def test_short_local_read_refuses_legacy_upload_publication(self):
        source, destination, src, dst = self.route("upload-legacy")
        marker = self.root / "truncated-source"
        self.inject_transport_before_exec('''
if any("bcmr-upload-create" in word for word in words) and not os.path.exists(%r):
    os.truncate(%r, 2)
    open(%r, 'w').close()
''' % (str(marker), str(source), str(marker)))
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertTrue(marker.exists(), "source truncation did not reach the staging request")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    def test_upload_staging_preserves_newline_at_end_of_parent_directory(self):
        source = self.put(self.local, "source", "new contents")
        for host in ("fixture", "legacy"):
            with self.subTest(host=host):
                directory = host + "-directory"
                sibling = self.put(self.home, directory + "/file", "leave this alone")
                result = self.run_bcmr("copy", "-Vfy", source, f"{host}:{directory}\n/file")
                self.assert_ok(result)
                self.assertEqual(sibling.read_text(), "leave this alone")
                self.assertEqual((self.home / (directory + "\n") / "file").read_text(), "new contents")

    # Verification belongs to the unpublished payload, including forced PUT.
    def test_failed_legacy_upload_verification_preserves_existing_target(self):
        _, destination, src, dst = self.route("upload-legacy")
        self.inject_transport_before_exec('''
import shlex
if len(words) == 1 and '>' not in words[0] and shlex.split(words[0])[:1] == ['cat']:
    os.execv('/bin/sh', ['sh', '-c', "printf 'incorrect verification payload'"])
''')
        result = self.run_bcmr("copy", "-f", "-y", "-V", src, dst)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    # Attribute failure must not publish the already received forced payload.
    def test_failed_legacy_upload_attributes_preserve_existing_target(self):
        _, destination, src, dst = self.route("upload-legacy")
        self.inject_transport_before_exec('''
if any('touch -m' in word for word in words):
    sys.stderr.write('fixture attribute failure\\n')
    sys.exit(9)
''')
        result = self.run_bcmr("copy", "-f", "-y", "-p", src, dst)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    def install_publish_race(self, destination, kind):
        marker = self.root / "publication-race"
        outside = self.put(self.root, "outside-race-target", "outside bytes")
        self.inject_transport_before_exec('''
if any('bcmr-upload-commit' in word for word in words):
    destination = %r
    if os.path.lexists(destination):
        os.unlink(destination)
    if %r == 'directory':
        os.mkdir(destination)
    elif %r == 'symlink':
        os.symlink(%r, destination)
    else:
        with open(destination, 'w') as stream:
            stream.write('concurrent target')
    open(%r, 'w').close()
''' % (str(destination), kind, kind, str(outside), str(marker)))
        return marker, outside

    # A late directory must not turn the file's final path into a container.
    def test_forced_legacy_upload_directory_race_preserves_competing_directory(self):
        _, destination, src, dst = self.route("upload-legacy")
        marker, _ = self.install_publish_race(destination, "directory")
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertTrue(marker.exists(), "separate publication phase was not reached")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(destination.is_dir())
        self.assertEqual(list(destination.iterdir()), [])

    def test_forced_legacy_upload_symlink_race_never_writes_link_target(self):
        _, destination, src, dst = self.route("upload-legacy")
        marker, outside = self.install_publish_race(destination, "symlink")
        self.assert_ok(self.run_bcmr("copy", "-f", "-y", src, dst))
        self.assertTrue(marker.exists(), "separate publication phase was not reached")
        self.assertFalse(destination.is_symlink())
        self.assertEqual(destination.read_text(), "new replacement bytes")
        self.assertEqual(outside.read_text(), "outside bytes")

    def test_legacy_upload_target_created_at_publication_is_preserved(self):
        source = self.put(self.local, "commit-race-source.txt", "incoming")
        destination = self.home / "commit-race-target.txt"
        marker, _ = self.install_publish_race(destination, "file")
        result = self.run_bcmr("copy", source, f"legacy:{destination}")
        self.assertTrue(marker.exists(), "separate publication phase was not reached")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "concurrent target")

    # Staging must retain existing ACL/xattr security, as truncation did.
    def test_forced_upload_preserves_existing_extended_attributes(self):
        xattr = shutil.which("xattr")
        if not hasattr(os, "setxattr") and not xattr:
            self.skipTest("extended attributes are unavailable")
        for mode, flags in (("upload-legacy", ()), ("upload-serve", ("-p",)),
                            ("upload-serve", ("-V",))):
            with self.subTest(mode=mode, flags=flags):
                _, destination, src, dst = self.route(mode)
                try:
                    if hasattr(os, "setxattr"):
                        os.setxattr(destination, "user.bcmr-preserve", b"existing label")
                    else:
                        subprocess.run([xattr, "-w", "user.bcmr-preserve", "existing label", str(destination)],
                                       check=True, capture_output=True)
                except OSError as error:
                    self.skipTest(f"fixture filesystem cannot store xattrs: {error}")
                self.assert_ok(self.run_bcmr("copy", "-f", "-y", *flags, src, dst))
                self.assertEqual(destination.read_text(), "new replacement bytes")
                try:
                    if hasattr(os, "getxattr"):
                        actual = os.getxattr(destination, "user.bcmr-preserve")
                    else:
                        result = subprocess.run([xattr, "-px", "user.bcmr-preserve", str(destination)],
                                                check=True, capture_output=True)
                        actual = bytes.fromhex(result.stdout.decode())
                except (OSError, subprocess.CalledProcessError):
                    actual = None
                self.assertEqual(actual, b"existing label", "staged overwrite dropped an existing xattr")

    # A failed metadata clone must fail closed before changing the old target.
    def test_failed_upload_security_copy_preserves_existing_target(self):
        _, destination, src, dst = self.route("upload-legacy")
        marker = self.root / "failed-security-copy"
        self.inject_transport_before_exec('''
if any('bcmr-upload-prepare' in word for word in words):
    words = [word.replace('/bin/cp -p', '/usr/bin/false')
                 .replace('cp --attributes-only', 'false --attributes-only') for word in words]
    open(%r, 'w').close()
''' % str(marker))
        result = self.run_bcmr("copy", "-f", "-y", src, dst)
        self.assertTrue(marker.exists(), "security preparation phase was not reached")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(destination.read_text(), "old destination bytes")
        self.assertEqual(list(destination.parent.glob(".bcmr.upload.*")), [])

    # Resume may restart mismatching/oversized files and append an empty prefix.
    def test_serve_upload_resume_can_restart_or_append_zero_without_force(self):
        source = self.put(self.local, "resume-source.txt", "replacement")
        for name, content in (("mismatch", "bad prefix"),
                              ("oversized", "destination is much larger than source"),
                              ("empty", "")):
            with self.subTest(case=name):
                destination = self.put(self.home, "resume-" + name, content)
                self.assert_ok(self.run_bcmr("copy", "-C", source, f"fixture:{destination}"))
                self.assertEqual(destination.read_text(), "replacement")

    # Empty trees must not hide errors from either initial or nested mkdir.
    def test_legacy_empty_directory_upload_rejects_blocked_remote_tree(self):
        source = self.local / "emptytree"
        source.mkdir()
        root_blocker = self.put(self.home, "blocked-root", "root bytes")
        result = self.run_bcmr("copy", "-r", "-P", "2", source, f"legacy:{root_blocker}")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("blocked-root", result.stderr)
        self.assertEqual(root_blocker.read_text(), "root bytes")

    def test_legacy_empty_subdirectory_upload_rejects_blocked_child(self):
        source = self.local / "nestedtree"
        (source / "child").mkdir(parents=True)
        destination = self.home / "tree-parent"
        blocker = self.put(destination, "nestedtree/child", "child bytes")
        result = self.run_bcmr("copy", "-r", "-P", "2", source, f"legacy:{destination}")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("tree-parent", result.stderr)
        self.assertEqual(blocker.read_text(), "child bytes")

    def test_verified_serve_rejects_inflight_source_edits_before_publication(self):
        self.env.update(SSH_CONNECTION="127.0.0.1 40000 127.0.0.1 22")
        for mode in ("download-serve", "upload-serve", "upload-batch"):
            for transport in ("ssh", "direct"):
                with self.subTest(mode=mode, transport=transport):
                    source, target, src, dst = self.route(mode)
                    operands = [src, dst]
                    if mode == "upload-batch":
                        other = self.local / "video-2.mov"
                        other.write_bytes(os.urandom(768 * 1024))
                        target = self.put(self.home / "batch", source.name, "old destination bytes")
                        operands = ["-P", "2", src, str(other), f"fixture:{target.parent}/"]
                    before = set(target.parent.iterdir())
                    event = fixture.assert_inflight_rewrite_refused(
                        self, source, "--direct=" + transport, *operands)
                    self.assertEqual(event["backend"], "direct" if transport == "direct" else "serve")
                    self.assertEqual(target.read_text(), "old destination bytes")
                    self.assertEqual(set(target.parent.iterdir()), before)

    # The direct striped path must create missing parents like ordinary GET.
    def test_direct_striped_download_creates_missing_file_parents(self):
        source = self.home / "large-source.bin"
        with source.open("wb") as stream:
            stream.write(b"striped source marker")
            stream.truncate(64 * 1024 * 1024 + 1)
        destination = self.dest / "missing/parents/target.bin"
        result = self.run_bcmr("copy", "--direct", "direct", "-P", "2",
                               f"fixture:{source}", destination)
        self.assert_ok(result)
        self.assertEqual(destination.stat().st_size, source.stat().st_size)
        def digest(path):
            hasher = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    hasher.update(block)
            return hasher.digest()
        self.assertEqual(digest(destination), digest(source))

    def test_direct_striped_verified_get_publishes_once_and_counts_progress(self):
        source = self.home / 'verified-large.bin'
        with source.open('wb') as stream:
            stream.write(b'multichannel')
            stream.seek(64 * 1024 * 1024 + 257)
            stream.write(b'end')
        destination = self.dest / 'received.bin'
        result = self.run_bcmr('copy', '--json', '--direct=direct', '-P', '2', '-V',
                               f'fixture:{source}', destination)
        self.assert_ok(result)
        self.assertEqual(result.stderr, '')
        summary = json.loads(result.stdout.splitlines()[-1])
        self.assertEqual(summary['backend'], 'direct')
        self.assertTrue(summary['verified'])
        self.assertEqual(summary['bytes_transferred'], source.stat().st_size)
        self.assertEqual(summary['items_done'], 1)
        self.assertEqual(summary['items_total'], 1)
        import filecmp
        self.assertTrue(filecmp.cmp(source, destination, shallow=False))

    def test_transport_failure_during_destination_probe_stops_before_writing(self):
        source = self.put(self.local, 'source', 'incoming')
        destination = self.put(self.home, 'target', 'original')
        self.inject_transport_before_exec('''
if any('stat -L' in word and './target' in word for word in words):
    sys.stderr.write('fixture probe disconnected')
    sys.exit(255)
''')
        result = self.run_bcmr('copy', '--json', '-fy', source, 'fixture:target')
        self.assertNotEqual(result.returncode, 0, result)
        self.assertEqual(result.stderr, '')
        summary = json.loads(result.stdout.splitlines()[-1])
        self.assertIn('fixture probe disconnected', summary['error'])
        self.assertEqual(summary['bytes_transferred'], 0)
        self.assertEqual(destination.read_text(), 'original')
        self.assertEqual(list(self.home.iterdir()), [destination])

    def test_oversized_metadata_is_bounded_while_stderr_is_drained(self):
        source = self.put(self.local, 'source', 'incoming')
        self.inject_transport_before_exec('''
if any('stat -L' in word and './target' in word for word in words):
    sys.stderr.buffer.write(b'x' * (256 * 1024))
    sys.stderr.flush()
    sys.stdout.buffer.write(b'y' * (1024 * 1024 + 1))
    sys.stdout.flush()
    sys.exit(0)
''')
        result = self.run_bcmr('copy', '--json', '-fy', source, 'fixture:target')
        self.assertNotEqual(result.returncode, 0, result)
        self.assertIn('exceeds 1 MiB', json.loads(result.stdout.splitlines()[-1])['error'])
        self.assertFalse((self.home / 'target').exists())

    def test_unavailable_direct_connection_retries_only_serve_preflight(self):
        self.inject_transport_before_exec('''
if words[:2] == ['bcmr', 'serve']:
    try:
        os.mkdir('first-direct-attempt')
    except FileExistsError:
        pass
    else:
        sys.exit(1)
''')
        source = self.put(self.local, 'source', 'retain verification')
        result = self.run_bcmr('copy', '--json', '--direct=direct', '-P1', '-V',
                               source, 'fixture:target')
        self.assert_ok(result)
        self.assertEqual(result.stderr, '')
        summary = json.loads(result.stdout.splitlines()[-1])
        self.assertEqual(summary['backend'], 'serve')
        self.assertEqual(summary['fallback_reasons'], ['direct_unavailable'])
        self.assertTrue(summary['verified'])
        self.assertEqual((self.home / 'target').read_bytes(), source.read_bytes())

    def test_partial_serve_pool_stops_on_identity_failure_before_upload(self):
        self.inject_transport_before_exec('''
if words[:2] == ['bcmr', 'serve']:
    try:
        os.mkdir('first-session')
    except FileExistsError:
        sys.stderr.write('Host key verification failed.\\n')
        sys.exit(255)
''')
        tree = self.local / 'tree'
        self.put(tree, 'a', 'abc')
        self.put(tree, 'b', 'xyz')
        result = self.run_bcmr('copy', '-r', '--json', '-P', '2', tree, 'fixture:out/')
        self.assertNotEqual(result.returncode, 0, result)
        self.assertEqual(result.stderr, '')
        summary = json.loads(result.stdout.splitlines()[-1])
        self.assertEqual(summary['error_kind'], 'host_key_verification_failed', summary)
        self.assertNotIn('fallback_reasons', summary)
        self.assertFalse((self.home / 'out').exists())

    def test_serve_partial_pool_reuses_healthy_connection_before_mutation(self):
        self.inject_transport_before_exec('''
if words[:2] == ['bcmr', 'serve']:
    try:
        os.mkdir('first-session')
    except FileExistsError:
        sys.exit(9)
''')
        tree = self.local / 'tree'
        self.put(tree, 'a', 'abc')
        self.put(tree, 'b', 'xyz')
        result = self.run_bcmr('copy', '-r', '--json', '-P', '4', tree, 'fixture:out/')
        self.assert_ok(result)
        self.assertEqual(result.stderr, '')
        summary = json.loads(result.stdout.splitlines()[-1])
        self.assertEqual(summary['backend'], 'serve')
        self.assertEqual(summary['fallback_reasons'], ['reduced_parallelism'])
        self.assertEqual(summary['items_done'], 2)
        self.assertEqual((self.home / 'out/tree/a').read_text(), 'abc')
        self.assertEqual((self.home / 'out/tree/b').read_text(), 'xyz')


if __name__ == "__main__":
    unittest.main(verbosity=2)
