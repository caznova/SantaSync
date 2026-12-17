"""Check both the live refusal and the owner's evidence-preserving way out."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class JournalPolicy(unittest.TestCase):
    def test_unexplained_growth_is_not_overwritten_or_acknowledged(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    with journal.open('ab') as f:
                        f.write(b'unexamined')
                    before = journal.read_bytes()
                    self.assertEqual(request(addr, 'POST', 'log', b'x', **{'X-SSync-Record-Id': 'aa'*16})[0], 500)
                    self.assertEqual(journal.read_bytes(), before)
                    self.assertEqual(request(addr, 'GET', 'vault'), (200, b'v'))
                    self.assertEqual(request(addr, 'PUT', 'vault', b'y', **{'If-None-Match': '*'})[0], 500)
                    self.assertEqual(journal.read_bytes(), before)
                finally:
                    server.terminate()
                    server.wait(timeout=30)

    def test_incomplete_count_preserves_whole_original_before_cut(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with subprocess.Popen(cmd(tmp), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    self.assertTrue(server.stdout.readline().startswith('listening on '))
                finally:
                    server.terminate()
                    server.wait(timeout=30)
            journal = root / 'journal'
            prefix = journal.read_bytes()
            candidate = b'SSJ1' + (16384).to_bytes(4, 'big') + b'\x01'
            damaged = prefix + candidate * 3640 + bytes(32768)
            journal.write_bytes(damaged)
            r = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertNotEqual(r.returncode, 0)
            self.assertIn('budget exhausted', r.stdout + r.stderr)
            self.assertEqual(journal.read_bytes(), damaged)
            r = subprocess.run([BIN, 'recover', '--data-dir', tmp], capture_output=True, text=True, check=True)
            self.assertIn('at least 0 valid frames', r.stdout)
            self.assertIn('recovered log_head=0', r.stdout)
            self.assertEqual(journal.read_bytes(), prefix)
            saved, = root.glob('journal.damaged-*')
            self.assertEqual(saved.read_bytes(), damaged)


if __name__ == '__main__':
    unittest.main()
