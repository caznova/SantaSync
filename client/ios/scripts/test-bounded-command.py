#!/usr/bin/env python3
"""Host-only regressions for gate exit/FD/owned-process handling."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

RUNNER = str(Path(__file__).with_name('bounded-command.py'))


class BoundedCommandTests(unittest.TestCase):
    def run_command(self, seconds, code, **kwargs):
        return subprocess.run([sys.executable, RUNNER, str(seconds), sys.executable,
                               '-c', code], timeout=12, **kwargs)

    def test_real_exit_is_preserved(self):
        for code in (0, 7, 65):
            self.assertEqual(self.run_command(2, f'raise SystemExit({code})').returncode, code)

    def test_signal_exit_is_nonzero(self):
        self.assertEqual(self.run_command(2, 'import os,signal; os.kill(os.getpid(), signal.SIGTERM)').returncode, 143)

    def test_inherited_fd_is_preserved(self):
        with tempfile.TemporaryFile() as source:
            source.write(b'export bytes'); source.seek(0)
            result = self.run_command(2, f'import os; assert os.read({source.fileno()}, 32) == b"export bytes"',
                                      pass_fds=(source.fileno(),))
            self.assertEqual(result.returncode, 0)

    def test_timeout_retires_descendant_after_leader_exits(self):
        with tempfile.TemporaryDirectory() as tmp:
            heartbeat = Path(tmp)/'heartbeat'
            descendant = ('import signal,time,pathlib; signal.signal(signal.SIGTERM, signal.SIG_IGN); '
                          f'p=pathlib.Path({str(heartbeat)!r}); '
                          '\nwhile True: p.write_text(str(time.monotonic())); time.sleep(.05)')
            parent = f'import subprocess,sys,time; subprocess.Popen([sys.executable,"-c",{descendant!r}]); time.sleep(30)'
            self.assertEqual(self.run_command(1, parent).returncode, 124)
            before = heartbeat.read_text()
            time.sleep(.2)
            self.assertEqual(heartbeat.read_text(), before)

    def test_interrupt_retires_owned_child(self):
        child = subprocess.Popen([sys.executable, RUNNER, '30', sys.executable, '-c', 'import time; time.sleep(30)'])
        try:
            time.sleep(.5)
            child.send_signal(signal.SIGTERM)
            self.assertEqual(child.wait(timeout=8), 143)
        finally:
            if child.poll() is None:
                child.kill(); child.wait()


if __name__ == '__main__':
    unittest.main()
