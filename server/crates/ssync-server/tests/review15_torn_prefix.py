"""Measure how little of an actual emitted frame can require owner recovery."""
import os
from pathlib import Path
import random
import subprocess
import tempfile

from http_fixture import BIN, TOKEN, cmd, request


def check(root):
    env = dict(os.environ, SSYNC_TOKENS=TOKEN)
    p = subprocess.Popen(cmd(root), env=env, stdout=subprocess.PIPE, text=True)
    try:
        addr = p.stdout.readline().split()[-1]
        assert request(addr, 'PUT', 'vault', b'wrapped', **{'If-None-Match': '*'})[0] == 201
        journal = root / 'journal'
        before = journal.stat().st_size
        body = random.Random(1515).randbytes(64 * 1024)
        assert request(addr, 'POST', 'log', body, **{'X-SSync-Record-Id': 'ab' * 16})[0] == 201
    finally:
        p.terminate()
        p.wait(timeout=15)
    # Model the bytes present if the final append stopped mid-write; the
    # prefix comes from the real appender, not the reviewer's encoder.
    frame = journal.read_bytes()[before:]
    for length in (512, 2048, 4096, 8192, 32768):
        with journal.open('r+b') as f:
            f.truncate(before)
            f.seek(before)
            f.write(frame[:length])
        r = subprocess.run([BIN, 'verify', '--data-dir', root], capture_output=True, text=True)
        print(f'{length} bytes: rc={r.returncode} {r.stdout.splitlines()[0]}')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp))
