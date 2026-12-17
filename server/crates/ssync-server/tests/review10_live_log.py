"""A retry must not acknowledge changed log bytes after a live storage fault."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import TOKEN, cmd, request


class LiveLogTest(unittest.TestCase):
    def test_retry_does_not_certify_damaged_payload(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            p = subprocess.Popen(cmd(root), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                 stdout=subprocess.PIPE, text=True)
            try:
                addr = p.stdout.readline().strip().split()[-1]
                self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                headers = {'X-SSync-Record-Id': '11' * 16}
                self.assertEqual(request(addr, 'POST', 'log', b'A', **headers)[0], 201)
                with (root / 'journal').open('r+b') as f:
                    f.seek(-33, os.SEEK_END)  # last payload byte, immediately before checksum
                    self.assertEqual(f.read(1), b'A')
                    f.seek(-1, os.SEEK_CUR)
                    f.write(b'B')
                retry = request(addr, 'POST', 'log', b'B', **headers)
                page = request(addr, 'GET', 'log')
                self.assertFalse(retry[0] == 200 or (page[0] == 200 and page[1][28:] == b'B'),
                                 (retry, page))
            finally:
                p.terminate()
                try:
                    p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
                p.stdout.close()


if __name__ == '__main__':
    unittest.main()
