"""A verified used restore must not be mistaken for interrupted first initialization."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from http_fixture import BIN, TOKEN, cmd, request


def start(root):
    return subprocess.Popen(cmd(root), env=dict(os.environ, SSYNC_TOKENS=TOKEN),
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def stop(p):
    p.terminate()
    try:
        p.communicate(timeout=15)
    except subprocess.TimeoutExpired:
        p.kill()
        p.communicate()


def check(base):
    source, dest, tools = (base / s for s in ('source', 'restored', 'tools'))
    p = start(source)
    try:
        addr = p.stdout.readline().split()[-1]
        assert request(addr, 'PUT', 'vault', b'wrapped', **{'If-None-Match': '*'})[0] == 201
        assert request(addr, 'POST', 'log', b'metadata', **{'X-SSync-Record-Id': 'cd' * 16})[0] == 201
    finally:
        stop(p)
    (source / 'LOCK').unlink()
    tools.mkdir()
    for name in ('restore.sh', 'offline-config.sh', 'sync-copy.py'):
        shutil.copy2(Path(__file__).resolve().parents[3] / 'deploy' / name, tools / name)
    (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={dest}\n'
                                f'SSYNC_BIN={Path(BIN).resolve()}\n')
    subprocess.run([tools / 'restore.sh', '--source-stopped', source, dest], check=True)
    print('restored LOCK:', (dest / 'LOCK').read_bytes())
    # Relocate only our fixture's journal to simulate the known loss; do not
    # change the verified backup or the marker chosen by the restore.
    (dest / 'journal').rename(base / 'lost-journal')
    p = start(dest)
    try:
        line = p.stdout.readline().strip()
        if line:
            addr = line.split()[-1]
            print('after loss:', request(addr, 'GET', 'vault'), request(addr, 'GET', 'log/head'))
        assert not line and p.wait(timeout=15) != 0, 'restarted a verified used vault as empty'
    finally:
        stop(p)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp))
