"""Check that a changed EOF is not silently accepted as the append position."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import BIN, TOKEN, cmd, request


class AppendPoint(unittest.TestCase):
    def test_do_not_acknowledge_past_a_shortened_journal(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'journal'
            with subprocess.Popen(cmd(tmp), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                                  stdout=subprocess.PIPE, text=True) as server:
                try:
                    addr = server.stdout.readline().split()[-1]
                    self.assertEqual(request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0], 201)
                    self.assertEqual(request(addr, 'POST', 'log', b'first',
                                             **{'X-SSync-Record-Id': 'aa' * 16})[0], 201)
                    # Model loss of the last checksum. Do not read the frame first.
                    os.truncate(journal, journal.stat().st_size - 32)
                    response = request(addr, 'POST', 'log', b'second', **{'X-SSync-Record-Id': 'bb' * 16})
                finally:
                    server.terminate()
                    server.wait(timeout=10)
            recovery = subprocess.run([BIN, 'recover', '--data-dir', tmp], capture_output=True, text=True)
            self.assertGreaterEqual(response[0], 500, (response, recovery.stdout))


if __name__ == '__main__':
    unittest.main()
