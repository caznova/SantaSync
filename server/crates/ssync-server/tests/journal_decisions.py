"""Read-only refusal on lockless copies; live pages must fail before headers."""
import contextlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from http_fixture import TOKEN, cmd, request

ENV = dict(os.environ, SSYNC_TOKENS=TOKEN)


@contextlib.contextmanager
def running(root, log):
    with subprocess.Popen(cmd(root), env=ENV, stdout=subprocess.PIPE, stderr=log, text=True) as p:
        try:
            line = p.stdout.readline()
            assert line.startswith('listening on '), line
            yield line.split()[-1]
        finally:
            p.terminate()
            p.wait(timeout=40)


def seed(addr, root):
    assert request(addr, 'PUT', 'vault', b'keys', **{'If-None-Match': '*'})[0] == 201
    for n in (1, 2, 3):
        if n == 2:
            offset = (root / 'journal').stat().st_size
        assert request(addr, 'POST', 'log', b'payload', **{'X-SSync-Record-Id': f'{n:032x}'})[0] == 201
    return offset


class JournalDecisions(unittest.TestCase):
    def test_refused_lockless_copy_is_unchanged(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with running(root, subprocess.DEVNULL) as addr:
                offset = seed(addr, root)
            (root / 'LOCK').unlink()
            (root / 'tmp/.ssync-crashed').write_bytes(b'keep')
            path = root / 'journal'
            middle = bytearray(path.read_bytes())
            middle[offset] ^= 1
            for data in [b'X', b'SSJ1', middle]:
                with self.subTest(size=len(data)):
                    path.write_bytes(data)
                    def snapshot():
                        return {p.relative_to(root): p.read_bytes() if p.is_file() else None
                                for p in root.rglob('*')}
                    before = snapshot()
                    proc = subprocess.run(cmd(root), env=ENV, capture_output=True, timeout=40)
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn(b'empty LOCK', proc.stderr)
                    check = subprocess.run([cmd(root)[0], 'verify', '--source-stopped', '--data-dir', root], capture_output=True, timeout=40)
                    self.assertNotEqual(check.returncode, 0)
                    self.assertIn(f'offset {offset if data == middle else 0}'.encode(), check.stdout)
                    self.assertEqual(snapshot(), before)
                    # Each subtest models an independent lockless copy.

    def test_bad_second_frame_fails_entire_page_and_retry(self):
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryFile() as log:
            root = Path(tmp)
            with running(root, log) as addr:
                offset = seed(addr, root)
                with (root / 'journal').open('r+b') as f:
                    f.seek(offset)
                    f.write(b'X')
                self.assertEqual(request(addr, 'GET', 'log?limit=1')[0], 200)
                self.assertEqual(request(addr, 'GET', 'log')[0], 500)
                self.assertEqual(request(addr, 'POST', 'log', b'different length',
                                         **{'X-SSync-Record-Id': f'{2:032x}'})[0], 500)
            log.seek(0)
            lines = [l for l in log if b'status=500' in l]
            self.assertEqual(len(lines), 2, lines)
            self.assertTrue(all(f'journal at offset {offset}'.encode() in l for l in lines), lines)


if __name__ == '__main__':
    unittest.main()
