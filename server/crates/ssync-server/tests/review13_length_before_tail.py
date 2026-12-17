"""A torn append need not begin immediately after the last *certified* record."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class LengthBeforeTail(unittest.TestCase):
    def test_checked_record_precedes_an_interrupted_append(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    start = journal.stat().st_size
                    self.assertEqual(request(addr, 'POST', 'log', b'record', **{'X-SSync-Record-Id': 'ab'*16})[0], 201)
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            # One bit flips in the length of the acknowledged frame. No change
            # to mark, locator, type, body or checksum. Model one byte of the
            # next append reaching the device before a power loss.
            image = bytearray(journal.read_bytes())
            image[start + 7] ^= 1
            journal.write_bytes(image + b'S')
            check = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertNotEqual(check.returncode, 0, check.stdout)


    def test_one_damaged_span_crosses_the_next_mark(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    self.assertEqual(request(addr, 'POST', 'log', b'first', **{'X-SSync-Record-Id': 'aa'*16})[0], 201)
                    start = journal.stat().st_size
                    self.assertEqual(request(addr, 'POST', 'log', b'second', **{'X-SSync-Record-Id': 'bb'*16})[0], 201)
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            image = bytearray(journal.read_bytes())
            image[start - 1] ^= 1  # seq 1 checksum and seq 2 mark, adjacent
            image[start] ^= 1
            journal.write_bytes(image)
            check = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertNotEqual(check.returncode, 0, check.stdout)


if __name__ == '__main__':
    unittest.main()
