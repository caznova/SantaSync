"""Exclusion survives losing a pathname; confirmation is for stopped copies only."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from http_fixture import BIN, TOKEN, cmd, request


def run(*args):
    return subprocess.run(args, capture_output=True, text=True, timeout=30)


with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    source, dest = base / 'source', base / 'dest'
    tools = base / 'tools'
    shutil.copytree(Path(__file__).resolve().parents[3] / 'deploy', tools)
    (tools / '.env').write_text(f'SSYNC_RUN=native\nSSYNC_HOST_DATA_DIR={source}\nSSYNC_BIN={Path(BIN).resolve()}\n')
    verify = [BIN, 'verify', '--data-dir', source]
    restore = tools / 'restore.sh'
    lock = source / 'LOCK'
    for replace in (False, True):
        p = subprocess.Popen(cmd(source), env={**os.environ, 'SSYNC_TOKENS': TOKEN},
                             stdout=subprocess.PIPE, text=True)
        try:
            addr = p.stdout.readline().split()[-1]
            rid = {'X-SSync-Record-Id': 'ab' * 16}
            if not replace:
                assert request(addr, 'PUT', 'vault', b'v', **{'If-None-Match': '*'})[0] == 201
                assert request(addr, 'POST', 'log', b'saved', **rid)[0] == 201
            journal = source / 'journal'
            before = journal.read_bytes()
            lock.rename(base / 'held')
            if replace:
                lock.touch()
            assert request(addr, 'POST', 'log', b'saved', **rid)[0] == 500
            assert request(addr, 'PUT', 'vault', b'other', **{'If-None-Match': '*'})[0] == 500
            assert run(*verify, '--source-stopped').returncode != 0
            assert run(restore, '--source-stopped', source, dest).returncode != 0
            assert not dest.exists() and not dest.with_suffix('.incomplete').exists()
            (base / 'held').replace(lock)
            assert request(addr, 'POST', 'log', b'new', **{'X-SSync-Record-Id': 'cd' * 16})[0] == 500
            assert journal.read_bytes() == before
        finally:
            p.terminate()
            p.wait(timeout=40)

    lock.unlink()
    assert '--source-stopped' in run(*verify).stdout
    assert run(*verify, '--source-stopped').returncode == 0 and not lock.exists()
    for command, hint in [([restore, source, dest], '--source-stopped'),
                          ([tools / 'backup.sh', dest], 'empty LOCK')]:
        r = run(*command)
        assert r.returncode != 0 and hint in r.stderr, r
        assert not dest.exists() and not dest.with_suffix('.incomplete').exists()
    owned = source / 'tmp' / '.ssync-owned'
    owned.write_bytes(b'scratch')
    (source / 'tmp' / 'keep').write_bytes(b'foreign')
    (source / 'tmp' / '.ssync-directory').mkdir()
    r = run(restore, '--source-stopped', source, dest)
    assert r.returncode == 0, r
    assert not lock.exists() and owned.read_bytes() == b'scratch'
    assert (dest / 'LOCK').is_file() and (dest / 'journal').read_bytes() == before
    assert not (dest / 'tmp' / owned.name).exists()
    assert (dest / 'tmp' / 'keep').read_bytes() == b'foreign' and (dest / 'tmp' / '.ssync-directory').is_dir()
    assert run(BIN, 'verify', '--data-dir', dest).returncode == 0
print('LOCK identities, stopped confirmation, scratch scope and startable restore OK')
