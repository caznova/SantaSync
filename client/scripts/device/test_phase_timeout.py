"""No emulator needed: model a stuck adb client and a separately running instrumented app."""
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import run


class WedgedClient:
    returncode = None

    def __enter__(self): return self

    def __exit__(self, *_):
        # Popen.__exit__ really calls wait() without a timeout here.
        if self.returncode is None:
            raise AssertionError('unbounded wait for live adb client')

    def poll(self): return self.returncode

    def wait(self, timeout=None):
        if self.returncode is None:
            raise subprocess.TimeoutExpired('adb shell', timeout)
        return self.returncode

    def terminate(self): pass  # Ignore TERM just like a wedged helper.

    def kill(self): self.returncode = -9


class PhaseTimeoutTest(unittest.TestCase):
    def check_timeout(self, cut):
        r = run.Run.__new__(run.Run)
        r.d = Mock(adb=['adb', '-s', 'emulator-test'])
        r.args = {}; r.results = []
        client = WedgedClient()
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'OUT', Path(tmp)), \
                patch.object(run.sp, 'Popen', return_value=client), patch.object(run, 'text', return_value='uptime'), \
                patch.object(run, 'until', side_effect=RuntimeError('Timed out: barrier')):
            with self.assertRaises((subprocess.TimeoutExpired, RuntimeError)):
                r.test('interruptSync', cut=cut)
        self.assertIsNotNone(client.poll(), 'adb shell client leaked')
        r.d.call.assert_called_with('shell', 'am', 'force-stop', run.PKG)
        self.assertFalse(r.results[0]['passed'])

    def test_stuck_am_instrument(self): self.check_timeout(None)

    def test_missing_transfer_barrier(self): self.check_timeout(Mock())
