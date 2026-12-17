"""A connected supervisor that stops reading stderr cannot stall a blob fence or reply."""
import os
from pathlib import Path
import subprocess
import tempfile

import blake3
from http_fixture import cmd, request, TOKEN


def main():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        read, write = os.pipe()
        proc = subprocess.Popen(cmd(root), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                                stdout=subprocess.PIPE, stderr=write, text=True)
        try:
            addr = proc.stdout.readline().strip().split()[-1]
            body = b'one blob'
            ident = blake3.blake3(body).hexdigest()
            assert request(addr, 'PUT', 'blobs/' + ident, body)[0] == 201
            (root / 'blobs' / ident[:2] / ident[2:4] / ident).unlink()
            os.set_blocking(write, False)
            try:
                while True:
                    os.write(write, b'.' * 512)
            except BlockingIOError:
                pass
            os.set_blocking(write, True)
            assert request(addr, 'GET', 'blobs/' + ident)[0] == 404
            proc.terminate()
            assert proc.wait(timeout=60) == 0
        finally:
            proc.kill(); proc.wait(); proc.stdout.close()
            os.close(read); os.close(write)
    print('missing blob fenced and 404 delivered with a stalled stderr reader')


if __name__ == '__main__':
    main()
