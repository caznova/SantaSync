"""A shifted but intact suffix is evidence of middle damage, not a torn append."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class ShiftedSuffixTest(unittest.TestCase):
    def test_shifted_acknowledgements_are_not_a_cuttable_tail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            journal = root / 'journal'
            env = {**os.environ, 'SSYNC_TOKENS': TOKEN}
            p = subprocess.Popen(cmd(root), env=env, stdout=subprocess.PIPE, text=True)
            try:
                addr = p.stdout.readline().strip().split()[-1]
                self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                for n in (1, 2, 3):
                    self.assertEqual(request(addr, 'POST', 'log', bytes([n]),
                                             **{'X-SSync-Record-Id': f'{n:032x}'})[0], 201)
                    if n == 1:
                        offset = journal.stat().st_size
            finally:
                p.terminate()
                p.wait(timeout=10)
                p.stdout.close()
            original = journal.read_bytes()
            journal.write_bytes(original[:offset] + b'?' + original[offset:])
            result = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0, result.stdout)


if __name__ == '__main__':
    unittest.main()
