"""Model a wrong byte on staged evidence storage before the copy is complete."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from http_fixture import BIN, TOKEN, cmd, request


def check(root):
    p = subprocess.Popen(cmd(root), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                         stdout=subprocess.PIPE, text=True)
    journal = root / 'journal'
    try:
        addr = p.stdout.readline().split()[-1]
        assert request(addr, 'PUT', 'vault', b'wrapped', **{'If-None-Match': '*'})[0] == 201
        good = journal.stat().st_size
        for seq, body in enumerate([b'one', b'two'] + [b'\xff' * (8 << 20)] * 3, 1):
            assert request(addr, 'POST', 'log', body, **{'X-SSync-Record-Id': f'{seq:032x}'})[0] == 201
            if seq == 2:
                victim = journal.stat().st_size - 33  # last payload byte, before the checksum
    finally:
        p.terminate()
        p.wait(timeout=15)
    with journal.open('r+b') as f:
        f.seek(good)
        f.write(b'!')  # damaged first log frame: explicit recovery, not a tail cut
    original = journal.read_bytes()
    p = subprocess.Popen([BIN, 'recover', '--data-dir', root], stdout=subprocess.PIPE, text=True)
    injected = False
    try:
        deadline = time.monotonic() + 90
        while p.poll() is None and time.monotonic() < deadline:
            for stage in (root / 'tmp').glob('.ssync-evidence-*'):
                try:
                    with stage.open('r+b', buffering=0) as f:
                        n = os.fstat(f.fileno()).st_size
                        if victim < n < len(original):
                            f.seek(victim)
                            assert f.read(1) == b'o'
                            f.seek(victim)
                            f.write(b'!')
                            injected = True
                except FileNotFoundError:
                    pass
            if injected:
                break
            time.sleep(.001)
        out, _ = p.communicate(timeout=30)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
    assert injected, 'did not observe a partially written stage'
    copies = list(root.glob('journal.damaged-*'))
    equal = any(f.read_bytes() == original for f in copies)
    cut = journal.stat().st_size == good
    print(f'recover={p.returncode}, reported_seq2={"seq=2" in out}, cut={cut}, exact_evidence={equal}')
    assert not cut or equal, 'cut original but did not retain the acknowledged suffix intact'


if __name__ == '__main__' and sys.platform == 'darwin':
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp))
