"""A data directory must contain every newly acknowledged append at next start."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class Identity(unittest.TestCase):
    def test_append_after_journal_inode_replacement(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    # Maintenance software replaces an inode, preserving every byte.
                    copy = journal.with_suffix('.copy')
                    shutil.copyfile(journal, copy)
                    os.replace(copy, journal)
                    reply = request(addr, 'POST', 'log', b'new', **{'X-SSync-Record-Id': 'ab' * 16})
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            verify = subprocess.run([BIN, 'verify', '--data-dir', tmp], capture_output=True, text=True)
            self.assertGreaterEqual(reply[0], 500, (reply, verify.stdout))


    def test_retry_after_detectable_eof_change(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    header = {'X-SSync-Record-Id': 'ab' * 16}
                    self.assertEqual(request(addr, 'POST', 'log', b'first', **header)[0], 201)
                    self.assertEqual(request(addr, 'POST', 'log', b'last', **{'X-SSync-Record-Id': 'cd'*16})[0], 201)
                    os.truncate(journal, journal.stat().st_size - 1)
                    reply = request(addr, 'POST', 'log', b'first', **header)
                    self.assertGreaterEqual(reply[0], 500, reply)
                finally:
                    server.terminate()
                    server.wait(timeout=10)


if __name__ == '__main__':
    unittest.main()
