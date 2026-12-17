"""A client paused inside a read POST must not own any reply memory."""
import http.client
import os
import socket
import subprocess
import tempfile
import unittest

from http_fixture import TOKEN, cmd, request


class PausedMissing(unittest.TestCase):
    def test_exclusive_page_while_receiving(self):
        with tempfile.TemporaryDirectory() as root, subprocess.Popen(
                cmd(root), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                stdout=subprocess.PIPE, text=True) as server:
            try:
                addr = server.stdout.readline().split()[-1]
                self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                size = 8 << 20
                for seq in range(1, 11):
                    self.assertEqual(request(addr, 'POST', 'log', bytes([seq]) * size,
                                             **{'X-SSync-Record-Id': f'{seq:032x}'})[0], 201)
                host, port = addr.rsplit(':', 1)
                with socket.create_connection((host, int(port)), timeout=60) as paused:
                    paused.sendall((f'POST /v1/blobs/missing HTTP/1.1\r\nHost: {addr}\r\n'
                                    f'Authorization: Bearer {TOKEN}\r\nExpect: 100-continue\r\n'
                                    'Content-Length: 10\r\n\r\n').encode())
                    # Hyper issues 100 only when the handler polls the body.
                    with paused.makefile('rb') as stream:
                        self.assertIn(b' 100 ', stream.readline())
                        self.assertEqual(stream.readline(), b'\r\n')
                        paused.sendall(b'{"ids":[')
                        page = http.client.HTTPConnection(addr, timeout=60)
                        try:
                            page.request('GET', f'/v1/log?max_bytes={10*size}', headers={
                                'Authorization': 'Bearer ' + TOKEN})
                            r = page.getresponse()
                            self.assertEqual(r.status, 200)
                            for seq in range(1, 11):
                                self.assertEqual(r.read(28), seq.to_bytes(8, 'big') + size.to_bytes(4, 'big') + seq.to_bytes(16, 'big'))
                                self.assertTrue(r.read(size) == bytes([seq]) * size)
                            self.assertEqual(r.read(), b'')
                        finally:
                            page.close()
                        # A page that ran only after the idle timer closed the
                        # paused connection is not a pass.
                        paused.sendall(b']}')
                        self.assertIn(b' 200 ', stream.readline())
            finally:
                server.terminate()
                server.wait(timeout=45)


if __name__ == '__main__':
    unittest.main()
