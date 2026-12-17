#!/usr/bin/env python3
"""Harness regressions; run with the same pinned binaries as the real tests."""
import ast
import contextlib
import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent


class HarnessTests(unittest.TestCase):
    def test_unmount_floor_and_diagnostics(self):
        tree = ast.parse((HERE / 'test-vfs-upload-cooldown-real.py').read_text())
        tree.body = [n for n in tree.body if getattr(n, 'name', '') == 'check_unmount_window']
        namespace = {}
        exec(compile(tree, '<unmount-window>', 'exec'), namespace)
        check = namespace['check_unmount_window']
        for dirty in (False, True):
            with contextlib.redirect_stdout(io.StringIO()) as output:
                check(10, 10.2, 10.999, dirty)
            self.assertIn('dt_from_429=0.999000s', output.getvalue())
            for end in (11, 11.001, 12):
                with contextlib.redirect_stdout(io.StringIO()) as output:
                    with self.assertRaisesRegex(AssertionError, 'missed active cooldown:.*unmount_duration='):
                        check(10, 10.2, end, dirty)
                self.assertIn(f'dirty={dirty}', output.getvalue())
                self.assertIn('floor=1.000000s', output.getvalue())

    def test_firstbusy_hashes_fail_closed_even_optimized(self):
        # Hermetic: never inherit the caller's binaries or digests, and never
        # launch them. Each case leaves exactly one pin unsatisfied.
        for optimized in (False, True):
            for failure in ('missing', 'daemon', 'server'):
                with self.subTest(optimized=optimized, failure=failure), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    evidence = root / 'evidence'
                    daemon = root / 'fake-daemon'
                    server = root / 'fake-server'
                    daemon.write_text('not the daemon')
                    server.write_text('not the pinned server')
                    env = {k: v for k, v in os.environ.items() if not k.startswith('SSYNC_')}
                    env.update({'PYTHONDONTWRITEBYTECODE': '1',
                                'SSYNC_EVIDENCE_DIR': str(evidence),
                                'SSYNC_SERVER_BIN': str(server),
                                'SSYNC_DAEMON_BIN': str(daemon)})
                    if failure == 'daemon':
                        env['SSYNC_DAEMON_SHA256'] = '0' * 64
                        expected = f'unverified binary: {daemon}'
                    elif failure == 'server':
                        env['SSYNC_DAEMON_SHA256'] = hashlib.sha256(daemon.read_bytes()).hexdigest()
                        expected = f'unverified binary: {server}'
                    else:
                        expected = 'SSYNC_DAEMON_SHA256'
                    command = [sys.executable] + (['-O'] if optimized else [])
                    result = subprocess.run(command + [str(HERE / 'test-firstbusy-caller-real.py')],
                                            env=env, capture_output=True, text=True, timeout=15)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(expected, result.stderr)
                    other = server if failure == 'daemon' else daemon
                    if failure != 'missing':
                        self.assertNotIn(f'unverified binary: {other}', result.stderr)
                    self.assertFalse(evidence.exists(), 'must reject before evidence/server setup')

    def test_wrapper_child_exit_with_parent_stdin_open(self):
        self.wrapper_case(close_input=False)

    def test_wrapper_caller_eof_does_not_stop_child(self):
        self.wrapper_case(close_input=True)

    def wrapper_case(self, close_input):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            child = root / 'child'
            # This controlled child exits only on an explicit owned test marker;
            # EOF from the caller must not close/kill the stage-owning helper.
            child.write_text(f'#!{sys.executable}\n' +
                             'import json, os, pathlib, time\n' +
                             'root = pathlib.Path(os.environ["SSYNC_VFS_CONTROL"])\n' +
                             'line = os.read(0, 65536)\n' +
                             'assert json.loads(line)["method"] == "status"\n' +
                             'print(json.dumps({"id": 1, "ok": True}), flush=True)\n' +
                             '(root / "ready").touch()\n' +
                             'while not (root / "finish").exists(): time.sleep(.01)\n')
            child.chmod(0o700)
            env = {**os.environ, 'SSYNC_DAEMON_BIN': str(child),
                   'SSYNC_VFS_CONTROL': str(root)}
            proc = subprocess.Popen([sys.executable, str(HERE / 'test-vfs-teardown-callers-real.py'),
                                     '--wrapper'], env=env, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                # Split input exercises raw-reader buffering, not only whole lines.
                proc.stdin.write(b'{"id":1,'); proc.stdin.flush()
                time.sleep(.02)
                proc.stdin.write(b'"method":"status","params":{}}\n'); proc.stdin.flush()
                deadline = time.monotonic() + 5
                while not (root / 'ready').exists():
                    self.assertIsNone(proc.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.01)
                if close_input:
                    proc.stdin.close()
                    time.sleep(.2)
                    self.assertIsNone(proc.poll(), 'caller EOF must retain helper')
                    os.kill(int((root / 'daemon.pid').read_text()), 0)
                (root / 'finish').touch()
                # Deliberately wait BEFORE closing caller stdin: the old buffered
                # reader aborts here on Python 3.15 (_enter_buffered_busy).
                rc = proc.wait(timeout=5)
                stderr = proc.stderr.read()
                self.assertEqual(rc, 0, stderr.decode(errors='replace'))
                self.assertEqual((root / 'daemon.exit').read_text(), '0')
                self.assertEqual(stderr, b'')
                self.assertIn(b'"ok": true', proc.stdout.read())
                self.assertEqual(len((root / 'ipc.jsonl').read_text().splitlines()), 2)
            finally:
                (root / 'finish').touch()
                if not proc.stdin.closed:
                    proc.stdin.close()
                proc.wait(timeout=5)
                proc.stdout.close()
                proc.stderr.close()


if __name__ == '__main__':
    unittest.main(verbosity=2)
