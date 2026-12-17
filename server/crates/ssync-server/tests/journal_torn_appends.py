"""A torn real append must start by itself, preserving the exact bytes cut."""
from contextlib import contextmanager
import os
from pathlib import Path
import random
import subprocess
import tempfile
import time

from http_fixture import BIN, TOKEN, cmd, request


@contextmanager
def running(root):
    with subprocess.Popen(cmd(root), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                          stdout=subprocess.PIPE, text=True) as server:
        try:
            ready = server.stdout.readline()
            assert ready.startswith('listening on '), ready
            yield ready.split()[-1]
        finally:
            server.terminate()
            server.wait(timeout=40)


def check(root, size):
    journal = root / 'journal'
    with running(root) as addr:
        assert request(addr, 'PUT', 'vault', b'wrapped', **{'If-None-Match': '*'})[0] == 201
        prefix = journal.read_bytes()
        body = random.Random(2121).randbytes(size)
        assert request(addr, 'POST', 'log', body, **{'X-SSync-Record-Id': 'cd' * 16})[0] == 201
    frame = journal.read_bytes()[len(prefix):]
    assert body in frame
    for keep in (len(frame) // 2, len(frame) - 1):
        tail = frame[:keep]
        journal.write_bytes(prefix + tail)
        start = time.monotonic()
        verified = subprocess.run([BIN, 'verify', '--data-dir', root],
                                  capture_output=True, text=True, timeout=120)
        print(f'{size=} {keep=} verify {time.monotonic()-start:.4f}s load {os.getloadavg()}')
        assert verified.returncode == 0 and 'note: journal tail' in verified.stdout, verified
        assert journal.read_bytes() == prefix + tail
        start = time.monotonic()
        with running(root) as addr:
            print(f'{size=} {keep=} start {time.monotonic()-start:.4f}s load {os.getloadavg()}')
            assert request(addr, 'GET', 'log/head') == (200, b'{"seq":0}')
        assert journal.read_bytes() == prefix
        assert any(p.read_bytes() == tail for p in root.glob('journal.tail-*'))


if __name__ == '__main__':
    for size in (4096, 65536, 8 << 20):
        with tempfile.TemporaryDirectory() as directory:
            check(Path(directory), size)
