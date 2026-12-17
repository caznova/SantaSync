"""No further journal writes after the server diagnoses a bad committed frame."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class DamageFence(unittest.TestCase):
    def test_append_after_failed_live_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with subprocess.Popen(cmd(root), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as p:
                try:
                    addr = p.stdout.readline().strip().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    log = lambda i: request(addr, 'POST', 'log', b'record', **{'X-SSync-Record-Id': i * 16})
                    self.assertEqual(log('aa')[0], 201)
                    with (root / 'journal').open('r+b') as f:
                        f.seek(-33, os.SEEK_END)
                        f.write(b'!')  # one storage fault; no subsequent fault
                    self.assertEqual(request(addr, 'GET', 'log')[0], 500)
                    response = log('bb')
                finally:
                    p.terminate()
                    p.wait(timeout=10)
            r = subprocess.run([BIN, 'recover', '--data-dir', tmp], capture_output=True, text=True, check=True)
            self.assertGreaterEqual(response[0], 500, (response, r.stdout))


if __name__ == '__main__':
    unittest.main()
