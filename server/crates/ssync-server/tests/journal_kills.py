"""SIGKILL a disposable server during concurrent appends. Usage: journal_kills.py [rounds]."""
import concurrent.futures
import http.client
import json
import os
import random
import signal
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

from http_fixture import TOKEN, cmd, request


def start(root):
    p = subprocess.Popen(cmd(root), stdout=subprocess.PIPE, text=True,
                         env=dict(os.environ, SSYNC_TOKENS=TOKEN))
    line = p.stdout.readline()
    if not line.startswith('listening on '):
        p.kill(); p.wait()
        raise AssertionError('server failed before ready')
    p.stdout.close()
    return p, line.split()[-1]


def check(addr, after, ack):
    status, raw = request(addr, 'GET', 'log/head')
    assert status == 200
    head = json.loads(raw)['seq']
    assert head >= max(ack, default=after)
    while after < head:
        status, page = request(addr, 'GET', f'log?after={after}&limit=128')
        assert status == 200 and page
        pos = 0
        while pos < len(page):
            seq = int.from_bytes(page[pos:pos+8], 'big')
            length = int.from_bytes(page[pos+8:pos+12], 'big')
            end = pos+28+length
            assert seq == after+1 and length > 0 and end <= len(page)
            if seq in ack:
                assert (page[pos+12:pos+28], page[pos+28:end]) == ack[seq]
            after, pos = seq, end
    assert after == head
    return head


def run(root, rounds):
    p, addr = start(root)
    ack = {}
    head = 0
    try:
        assert request(addr, 'PUT', 'vault', b'keys', **{'If-None-Match': '*'})[0] == 201
        for _ in range(rounds):
            ready, stop = threading.Event(), threading.Event()
            def writer():
                while not stop.is_set():
                    rid = os.urandom(16)
                    body = os.urandom(random.choice((15, 1024, 90000)))
                    try:
                        status, raw = request(addr, 'POST', 'log', body, **{'X-SSync-Record-Id': rid.hex()})
                    except (http.client.HTTPException, OSError):
                        if not stop.is_set():
                            raise
                        return
                    assert status == 201
                    n = json.loads(raw)['seq']
                    assert n not in ack and n > head
                    ack[n] = (rid, body)
                    ready.set()
            with concurrent.futures.ThreadPoolExecutor(4) as pool:
                workers = [pool.submit(writer) for _ in range(4)]
                try:
                    assert ready.wait(60), 'no successful append before kill'
                finally:
                    stop.set(); p.kill(); assert p.wait() == -signal.SIGKILL
                for w in workers:
                    w.result()
            p, addr = start(root)
            head = check(addr, head, ack)
        check(addr, 0, ack)  # re-read every acknowledged byte, not just the last page
        print(f'{rounds} real kills, head {head}, {len(ack)} acknowledgements, 0 wrong')
    finally:
        if p.poll() is None:
            p.terminate(); assert p.wait(timeout=40) == 0


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        run(Path(tmp)/'data', int(sys.argv[1]) if len(sys.argv)>1 else 100)
