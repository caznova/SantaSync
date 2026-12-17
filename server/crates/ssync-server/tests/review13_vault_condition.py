"""Replacing the current header must not mask that its version was lost."""
import http.client
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class VaultCondition(unittest.TestCase):
    def test_if_match_uses_the_stored_header(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    conn = http.client.HTTPConnection(addr, timeout=10)
                    try:
                        conn.request('PUT', '/v1/vault', b'first', {'Authorization': 'Bearer ' + TOKEN,
                                                                     'If-None-Match': '*'})
                        reply = conn.getresponse()
                        self.assertEqual(reply.status, 201)
                        tag = reply.getheader('ETag')
                        self.assertIsNotNone(tag)
                        reply.read()
                    finally:
                        conn.close()
                    with journal.open('r+b') as f:
                        f.seek(-33, os.SEEK_END)  # last wrapped-key byte, not a length/mark
                        byte = f.read(1)
                        f.seek(-1, os.SEEK_CUR)
                        f.write(bytes([byte[0] ^ 1]))
                    response = request(addr, 'PUT', 'vault', b'second', **{'If-Match': tag})
                    current = request(addr, 'GET', 'vault')
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            recover = subprocess.run([BIN, 'recover', '--data-dir', tmp], capture_output=True, text=True)
            self.assertGreaterEqual(response[0], 500, (response, current, recover.stdout))


if __name__ == '__main__':
    unittest.main()
