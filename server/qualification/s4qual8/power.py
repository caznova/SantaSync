"""File-fence model, not a block-device emulator. Run only in a fresh container."""
import contextlib
import os
from pathlib import Path
import shutil
import socket
import subprocess as sp
import threading
import time
import urllib.error
import urllib.request

ROOT = Path('/tmp/qual')
LIVE = ROOT / 'live'
PACKS = LIVE / 'packs'
ARM = ROOT / 'armed'
BIN = '/evidence/ssync-server-linux'
TOKEN = 't' * 40
IDS = ['6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85',
       'ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f']
DATA = [b'abc', b'hello']
SEG = '00000000.pack'


def http(i, put=False):
    req = urllib.request.Request('http://127.0.0.1:8787/v1/blobs/' + IDS[i],
                                 DATA[i] if put else None, {'Authorization': 'Bearer ' + TOKEN},
                                 method='PUT' if put else 'GET')
    try:
        with urllib.request.urlopen(req, timeout=8) as res:
            return res.status, res.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


@contextlib.contextmanager
def server(root, **options):
    with sp.Popen([BIN, '--listen', '127.0.0.1:8787', '--data-dir', root],
                  env={**os.environ, 'SSYNC_TOKENS': TOKEN, **options.pop('env', {})}, **options) as p:
        try:
            for _ in range(200):
                if p.poll() is not None:
                    raise RuntimeError(('startup', p.returncode))
                try:
                    with socket.create_connection(('127.0.0.1', 8787), .1):
                        break
                except OSError:
                    time.sleep(.02)
            else:
                raise TimeoutError('startup')
            yield
        finally:
            p.kill()
            p.wait()


def leaves():
    return {p.name: p.stat().st_ino for p in PACKS.iterdir()}


def collect():
    a, b = socket.socketpair()
    snapshots = []
    with a, b, server(LIVE, pass_fds=(b.fileno(),), env={
            'FENCE_FD': str(b.fileno()), 'LD_PRELOAD': '/tmp/flush.so'}):
        assert http(0, True)[0] == 201 and http(0) == (200, DATA[0])
        shutil.copytree(LIVE, ROOT / 'base', ignore=shutil.ignore_patterns('control.sock'))
        names = leaves()
        durable = {ino: (PACKS / name).read_bytes() for name, ino in names.items()}

        def capture(label):
            snapshots.append((label, {name: durable[ino] for name, ino in names.items()}))

        capture('seed')
        ARM.touch()
        result = []
        t = threading.Thread(target=lambda: result.append(http(1, True)[0]))
        t.start()
        with a.makefile('rb') as events:
            import select
            while t.is_alive():
                if not select.select([a], [], [], .05)[0]:
                    continue
                op, path = events.readline().decode().strip().split(' ')
                path = Path(path)
                if path == PACKS:
                    assert op == 'S'
                    names = leaves()
                elif op == 'S':
                    durable[path.stat().st_ino] = path.read_bytes()
                else:
                    assert op == 'D' and path.name == SEG
                capture(op + ':' + path.name)
                a.sendall(b'+')
        t.join()
        assert result == [201] and http(1) == (200, DATA[1])
        capture('after-201')
    return snapshots


def replay(idx, label, files, expected):
    case = ROOT / str(idx)
    src = case / 'src'
    restored = case / 'recovered'
    case.mkdir()
    shutil.copytree(ROOT / 'base', src)
    shutil.rmtree(src / 'packs')
    (src / 'packs').mkdir(mode=0o700)
    for name, body in files.items():
        (src / 'packs' / name).write_bytes(body)
    # Offline regular-file image: no mounts, loop devices or host writeback knobs.
    image = case / 'cut.ext4'
    sp.run(['mke2fs', '-q', '-F', '-t', 'ext4', '-d', src, image, '16384'], check=True)
    restored.mkdir()
    sp.run(['debugfs', '-R', f'rdump / {restored}', image], check=True)
    assert {p.name: p.read_bytes() for p in (restored/'packs').iterdir()} == files
    if expected == 'refuse':
        for args in [['verify'], ['--listen', '127.0.0.1:8787']]:
            r = sp.run([BIN, *args, '--data-dir', restored], capture_output=True, timeout=4,
                       env={**os.environ, 'SSYNC_TOKENS': TOKEN})
            print(args, r.returncode, (r.stdout + r.stderr).decode().strip())
            assert r.returncode == 1 and b'committed' in r.stdout + r.stderr
    else:
        with server(restored):
            assert http(0) == (200, DATA[0])
            response = http(1)
            assert (response == (200, DATA[1]) if expected == 200 else response[0] == 404)
            assert http(1, True)[0] == (200 if expected == 200 else 201)
            assert http(1) == (200, DATA[1])
        verify = sp.run([BIN, 'verify', '--data-dir', restored])
        if verify.returncode:
            print('HOLD', idx, label, 'HTTP matched; offline verify exit', verify.returncode, flush=True)
            return False
    print('PASS', idx, label, 'expected', expected, flush=True)
    return True


ROOT.mkdir()
snaps = collect()
labels = [s[0] for s in snaps]
print('observed', labels, flush=True)
drop = 'DROP' in os.environ
assert labels[:3] == ['seed', 'S:packs', ('D:' if drop else 'S:') + SEG]
assert labels[3].startswith('S:.ssync-pack-')
assert labels[4:] == ['S:packs', 'S:index', 'after-201']
ok = True
for i, (point, state) in enumerate(snaps):
    ok &= replay(i, point, state, 404 if i < 4 else ('refuse' if drop else 200))
raise SystemExit(0 if ok else 3)
