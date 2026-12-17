"""A scratch-storage bit flip before commit must not certify another blob."""
import http.client
import os
from pathlib import Path
import subprocess
import tempfile
import time

from http_fixture import TOKEN, cmd, request


def check(root, addr):
    payload = bytes(range(256)) * 256
    # Vault ETag and blob ID use the same BLAKE3-256; no extra test dependency.
    assert request(addr, 'PUT', 'vault', payload, **{'If-None-Match': '*'})[0] == 201
    c = http.client.HTTPConnection(addr, timeout=15)
    try:
        c.request('GET', '/v1/vault', headers={'Authorization': 'Bearer ' + TOKEN})
        reply = c.getresponse()
        blob = reply.getheader('ETag').strip('"')
        assert reply.read() == payload
        c.putrequest('PUT', '/v1/blobs/' + blob)
        c.putheader('Authorization', 'Bearer ' + TOKEN)
        c.putheader('Content-Length', len(payload))
        c.endheaders(payload[:-1])
        deadline = time.monotonic() + 10
        while True:
            stages = list((root / 'tmp').glob('*.upload'))
            if len(stages) == 1 and stages[0].stat().st_size == len(payload) - 1:
                break
            assert time.monotonic() < deadline, 'no partial staged upload'
            time.sleep(.01)
        with stages[0].open('r+b') as f:
            f.write(b'!')
        c.send(payload[-1:])
        reply = c.getresponse()
        reply.read()
        status, body = request(addr, 'GET', 'blobs/' + blob)
        print(f'PUT={reply.status} GET={status} matches_sent={body == payload}')
        assert reply.status == 500 and status == 404
    finally:
        c.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        p = subprocess.Popen(cmd(root), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                             stdout=subprocess.PIPE, text=True)
        try:
            check(root, p.stdout.readline().split()[-1])
        finally:
            p.terminate()
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
