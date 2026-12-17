"""A damaged guard is not a damaged checksum. Work on a stopped test vault."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class TailEvidence(unittest.TestCase):
    def test_guard_fault_does_not_hide_intact_checked_record(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            file = root / 'journal'
            with subprocess.Popen(cmd(root), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as p:
                try:
                    addr = p.stdout.readline().strip().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    start = file.stat().st_size
                    self.assertEqual(request(addr, 'POST', 'log', b'A' * 512,
                                             **{'X-SSync-Record-Id': 'aa' * 16})[0], 201)
                finally:
                    p.terminate()
                    p.wait(timeout=10)
            with file.open('r+b') as f:
                f.seek(start)
                self.assertEqual(f.read(4), b'SSJ1')
                self.assertGreaterEqual(int.from_bytes(f.read(4), 'big') // 256, 1)
                self.assertEqual(f.read(2), b'\x01\x00') # record, first guard byte
                f.seek(-1, os.SEEK_CUR)
                f.write(b'\x01')  # no byte of the locator, type, body or checksum changes
            r = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertNotEqual(r.returncode, 0, r.stdout)


if __name__ == '__main__':
    unittest.main()
