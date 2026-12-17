"""A final committed frame can be recognized even if its magic is damaged."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class MarkEvidence(unittest.TestCase):
    def test_boundary_magic_is_not_evidence_of_a_torn_body(self):
        self.check_fault(field=0)

    def test_eof_supplies_independent_length_for_last_frame(self):
        self.check_fault(field=7)

    def check_fault(self, field):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    off = journal.stat().st_size
                    self.assertEqual(request(addr, 'POST', 'log', b'x',
                                             **{'X-SSync-Record-Id': 'ab' * 16})[0], 201)
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            with journal.open('r+b') as f:
                f.seek(off)
                self.assertEqual(f.read(4), b'SSJ1')
                f.seek(off + field)
                original = f.read(1)[0]
                f.seek(-1, os.SEEK_CUR)
                f.write(bytes([original ^ 1]))
            check = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertNotEqual(check.returncode, 0, check.stdout)


if __name__ == '__main__':
    unittest.main()
