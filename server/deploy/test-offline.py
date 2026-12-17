#!/usr/bin/env python3
"""Integration check on disposable directories. Requires the native release binary,
Docker + Compose, and its matching server image (SSYNC_IMAGE). No published ports.
"""
import fcntl
import hashlib
import http.client
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time

DEPLOY = Path(__file__).resolve().parent
BIN = Path(os.environ.get('SSYNC_TEST_BIN', DEPLOY.parent / 'target/release/ssync-server')).resolve()
IMAGE = os.environ.get('SSYNC_IMAGE', 'ssync-server:local')
TOKEN = 't' * 40
READY_TIMEOUT_S = float(os.environ.get('SSYNC_READY_TIMEOUT_S', '30'))


class StartupError(RuntimeError):
    """Server or lock holder failed to become live and ready within the bounded timeout."""


def _read_text(path):
    return path.read_bytes().decode('utf-8', errors='replace') if path.exists() else ''


def _proc_diag(what, proc, stdout_path, stderr_path, extra=''):
    detail = f'{what} (rc={proc.poll()}); stdout={_read_text(stdout_path)!r}; stderr={_read_text(stderr_path)!r}'
    return f'{detail}; detail={extra!r}' if extra else detail


def _first_line_with_prefix(stdout_path, prefix):
    data = _read_text(stdout_path)
    if '\n' not in data:
        return None
    for raw in data.splitlines(keepends=True):
        if raw.endswith('\n'):
            line = raw.strip()
            if line.startswith(prefix):
                return line
    return None


def probe_http_ready(addr, token, timeout=5.0):
    conn_timeout = max(0.5, min(5.0, timeout))
    c = http.client.HTTPConnection(addr, timeout=conn_timeout)
    try:
        for path, headers in [
            ('/v1/health', {}),
            ('/v1/stats', {'Authorization': 'Bearer ' + token}),
        ]:
            c.request('GET', path, headers=headers)
            r = c.getresponse()
            body = r.read()
            if r.status != 200:
                return False, f'{path} returned {r.status}: {body!r}'
        return True, ''
    except (OSError, http.client.HTTPException) as exc:
        return False, str(exc)
    finally:
        c.close()


def wait_for_native_ready(proc, stdout_path, stderr_path, token,
                          timeout=READY_TIMEOUT_S, probe_fn=probe_http_ready):
    deadline = time.monotonic() + timeout
    last_err = ''
    while True:
        if proc.poll() is not None:
            raise StartupError(_proc_diag('native server exited early', proc, stdout_path, stderr_path))
        line = _first_line_with_prefix(stdout_path, 'listening on ')
        if line is not None:
            addr = line.split()[-1]
            remaining = deadline - time.monotonic()
            ok, err = probe_fn(addr, token, timeout=max(0.5, remaining))
            if proc.poll() is not None:
                raise StartupError(_proc_diag('native server exited early', proc, stdout_path, stderr_path))
            if ok:
                return addr
            last_err = err
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise StartupError(_proc_diag(
                f'native server not ready within {timeout}s', proc, stdout_path, stderr_path, last_err))
        time.sleep(min(0.05, remaining))


def probe_container_ready(name, token, env, timeout=10.0):
    try:
        r = subprocess.run(
            ['docker', 'exec', '-e', f'SSYNC_PROBE_TOKEN={token}', name, '/bin/sh', '-ec',
             'curl -fsS --max-time 5 http://127.0.0.1:8787/v1/health >/dev/null && '
             'curl -fsS --max-time 5 -H "Authorization: Bearer $SSYNC_PROBE_TOKEN" '
             'http://127.0.0.1:8787/v1/stats >/dev/null'],
            capture_output=True, text=True, env=env, timeout=max(1.0, min(10.0, timeout)))
    except subprocess.TimeoutExpired:
        return False, 'docker exec health/stats probe timed out'
    if r.returncode == 0:
        return True, ''
    return False, (r.stdout + r.stderr).strip()


def wait_for_container_ready(proc, name, stdout_path, stderr_path, token, env,
                             timeout=READY_TIMEOUT_S, probe_fn=probe_container_ready):
    deadline = time.monotonic() + timeout
    last_err = ''
    while True:
        if proc.poll() is not None:
            raise StartupError(_proc_diag(f'live container {name} exited early', proc, stdout_path, stderr_path))
        line = _first_line_with_prefix(stdout_path, 'listening on ')
        if line is not None:
            remaining = deadline - time.monotonic()
            ok, err = probe_fn(name, token, env, timeout=max(1.0, remaining))
            if proc.poll() is not None:
                raise StartupError(_proc_diag(f'live container {name} exited early', proc, stdout_path, stderr_path))
            if ok:
                return
            last_err = err
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise StartupError(_proc_diag(
                f'live container {name} not ready within {timeout}s', proc, stdout_path, stderr_path, last_err))
        time.sleep(min(0.1, remaining))


def wait_for_holder_ready(proc, stdout_path, stderr_path, expected_line='locked', timeout=READY_TIMEOUT_S):
    deadline = time.monotonic() + timeout
    while True:
        if proc.poll() is not None:
            raise StartupError(_proc_diag('VM lock holder exited early', proc, stdout_path, stderr_path))
        if _first_line_with_prefix(stdout_path, expected_line) == expected_line:
            if proc.poll() is not None:
                raise StartupError(_proc_diag('VM lock holder exited early', proc, stdout_path, stderr_path))
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise StartupError(_proc_diag(
                f'VM lock holder not ready within {timeout}s', proc, stdout_path, stderr_path))
        time.sleep(min(0.05, remaining))


def snapshot(root):
    return {p.relative_to(root): (p.stat().st_mtime_ns,
                                  hashlib.sha256(p.read_bytes()).digest() if p.is_file() else None)
            for p in [root, *root.rglob('*')]}


def check(where):
    root = where / 'vault'
    scripts = where / 'deploy'
    scripts.mkdir()
    for name in ['compose.yaml', 'backup.sh', 'restore-check.sh', 'offline-config.sh', 'verify.sh',
                 'restore.sh', 'recover.sh', 'sync-copy.py']:
        shutil.copy2(DEPLOY / name, scripts / name)
    daemon = subprocess.check_output(['docker', 'info', '--format', '{{.ID}}'], text=True).strip()
    assert daemon, 'Docker did not report an engine ID'
    def mode(run, engine=daemon):
        (scripts / '.env').write_text(f'SSYNC_HOST_DATA_DIR={root}\nSSYNC_HOST_TOKENS_FILE={where}/tokens\n'
                                      f'SSYNC_TAILSCALE_IP=127.0.0.1\nSSYNC_RUN={run}\nSSYNC_ENGINE_ID={engine}\nSSYNC_BIN={BIN}\n')
    mode('native')
    env = dict(os.environ, COMPOSE_PROJECT_NAME=f'ssync-offline-{os.getpid()}', SSYNC_IMAGE=IMAGE)
    logs_dir = where / 'logs'
    logs_dir.mkdir()
    dest = where / 'backup'
    backup = [scripts / 'backup.sh', dest]
    nat_out, nat_err = logs_dir / 'native.out', logs_dir / 'native.err'
    with nat_out.open('wb') as out_f, nat_err.open('wb') as err_f:
        p = subprocess.Popen([BIN, '--data-dir', root, '--listen', '127.0.0.1:0'],
                             env=dict(env, SSYNC_TOKENS=TOKEN), stdout=out_f, stderr=err_f)
    try:
        addr = wait_for_native_ready(p, nat_out, nat_err, TOKEN)
        c = http.client.HTTPConnection(addr, timeout=30)
        for method, route, headers in [
            ('PUT', 'vault', {'If-None-Match': '*'}),
            ('POST', 'log', {'X-SSync-Record-Id': '01' * 16}),
            ('PUT', 'blobs/6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85', {}),
        ]:
            c.request(method, '/v1/' + route, b'abc', dict(headers, Authorization='Bearer ' + TOKEN))
            r = c.getresponse()
            assert r.status == 201, r.read()
            r.read()
        c.close()
        out = subprocess.run(backup, capture_output=True, env=env)
        assert out.returncode and b'LOCK' in out.stderr and not dest.exists(), out
        assert p.poll() is None, _proc_diag('native server exited unexpectedly', p, nat_out, nat_err)
    finally:
        if p.poll() is None:
            p.send_signal(signal.SIGTERM)
            assert p.wait(timeout=60) == 0
    # This server is *not* in our Compose project. Readiness comes from
    # authenticated health/stats on the live server, not a delay, a raw
    # listening banner, or a VM-side lock acquired by the test itself.
    # A reachable daemon is not necessarily the configured daemon. With no
    # lock contention these tools would otherwise certify/copy the wrong vault.
    mode('container', 'different-daemon')
    for cmd in [backup, [scripts / 'verify.sh']]:
        out = subprocess.run(cmd, capture_output=True, env=env)
        assert out.returncode and b'engine' in out.stderr and not dest.exists(), out
    mode('container')
    name = f'ssync-offline-live-{os.getpid()}'
    live_out, live_err = logs_dir / 'live.out', logs_dir / 'live.err'
    with live_out.open('wb') as out_f, live_err.open('wb') as err_f:
        live = subprocess.Popen(['docker','run','--rm','--name',name,'--network','none',
                                 '-v', f'{root}:/data','-e',f'SSYNC_TOKENS={TOKEN}', IMAGE],
                                stdout=out_f, stderr=err_f)
    try:
        wait_for_container_ready(live, name, live_out, live_err, TOKEN, env)
        bad_env = dict(env, DOCKER_HOST=f'unix://{where}/absent.sock')
        bad_env.pop('DOCKER_CONTEXT', None)
        out = subprocess.run(backup, capture_output=True, env=bad_env)
        assert out.returncode and not dest.exists() and not Path(str(dest)+'.incomplete').exists(), out
        out = subprocess.run([scripts/'verify.sh'], capture_output=True, env=env)
        assert out.returncode and b'LOCK' in out.stdout + out.stderr, out
        assert live.poll() is None, _proc_diag('live container exited unexpectedly', live, live_out, live_err)
    finally:
        if live.poll() is None:
            subprocess.run(['docker', 'stop', name], check=True)
            live.wait(timeout=30)
        else:
            subprocess.run(['docker', 'rm', '-f', name], capture_output=True)
    # Independently started VM lock holder (not part of this Compose project).
    hold_out, hold_err = logs_dir / 'holder.out', logs_dir / 'holder.err'
    with hold_out.open('wb') as out_f, hold_err.open('wb') as err_f:
        holder = subprocess.Popen(['docker', 'run', '--rm', '-i', '--network', 'none',
                                   '--entrypoint', '/bin/sh', '-v', f'{root}:/data:ro', IMAGE,
                                   '-c', 'exec 9</data/LOCK; flock -xn 9 && echo locked && cat >/dev/null'],
                                  stdin=subprocess.PIPE, stdout=out_f, stderr=err_f)
    try:
        wait_for_holder_ready(holder, hold_out, hold_err)
        out = subprocess.run(backup, capture_output=True, env=env)
        assert out.returncode and b'LOCK' in out.stderr and not dest.exists(), out
        assert holder.poll() is None, _proc_diag('VM lock holder exited unexpectedly', holder, hold_out, hold_err)
    finally:
        if holder.stdin is not None and not holder.stdin.closed:
            holder.stdin.close()
        try:
            holder.wait(timeout=30)
        except subprocess.TimeoutExpired:
            holder.kill()
            holder.wait(timeout=10)
    # Pause the actual cp at entry (after both locks) and try both kernels.
    # EOF from the test or timeout also releases the child on assertion failure.
    tools = where / 'tools'
    tools.mkdir()
    cp = tools / 'cp'
    cp.write_text('#!/usr/bin/env python3\nimport os,socket,sys\n'
                  's=socket.socket(socket.AF_UNIX); s.settimeout(60); s.connect(os.environ["TEST_GATE"])\n'
                  'assert s.recv(1)==b"c"; s.close()\nos.execv("/bin/cp",sys.argv)\n')
    cp.chmod(0o755)
    with socket.socket(socket.AF_UNIX) as gate:
        gate.bind(str(where / 'gate'))
        gate.listen(1)
        gate.settimeout(60)
        gated = dict(env, PATH=str(tools) + ':' + env['PATH'], TEST_GATE=str(where / 'gate'))
        with subprocess.Popen(backup, env=gated) as copying, gate.accept()[0] as waiting:
            with (root / 'LOCK').open() as lock:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise AssertionError('cp did not hold host LOCK')
            attempt = subprocess.run(['docker', 'run', '--rm', '--network', 'none', '--entrypoint', 'flock',
                                      '-v', f'{root}:/data:ro', IMAGE, '-xn', '/data/LOCK', 'true'])
            assert attempt.returncode == 1, attempt
            waiting.sendall(b'c')
            assert copying.wait(timeout=60) == 0
    subprocess.run([scripts / 'restore-check.sh', dest], check=True, env=env)

    restored = where / 'restored'
    restored.mkdir()
    subprocess.run([scripts/'restore.sh', dest, restored], check=True, env=env)
    assert (restored/'journal').read_bytes() == (dest/'journal').read_bytes()
    untouched = snapshot(restored)
    out = subprocess.run([scripts/'restore.sh', dest, restored], capture_output=True, env=env)
    assert out.returncode and snapshot(restored) == untouched
    # Same Compose service, private disposable project, no published port.
    cfg = scripts/'compose.yaml'
    cfg.write_text(cfg.read_text().replace('    ports:\n', '    # no ports in test\n').replace('      - "${SSYNC_TAILSCALE_IP:?Set SSYNC_TAILSCALE_IP in deploy/.env}:8787:8787"\n', ''))
    (where/'tokens').write_text(TOKEN+'\n')
    compose = ['docker','compose','--env-file',scripts/'.env','-f',cfg]
    try:
        try:
            up = subprocess.run([*compose,'up','-d','--no-build','--wait','--wait-timeout',str(int(READY_TIMEOUT_S * 3)),'server'],
                                env=env, capture_output=True, text=True, timeout=READY_TIMEOUT_S * 3 + 30)
        except subprocess.TimeoutExpired as exc:
            c_logs = subprocess.run([*compose,'logs','--tail','60','server'], env=env, capture_output=True, text=True)
            raise StartupError(f'compose server up timed out; logs={c_logs.stdout!r}; err={c_logs.stderr!r}') from exc
        if up.returncode != 0:
            c_logs = subprocess.run([*compose,'logs','--tail','60','server'], env=env, capture_output=True, text=True)
            raise StartupError(f'compose server up failed (rc={up.returncode}); stdout={up.stdout!r}; stderr={up.stderr!r}; logs={c_logs.stdout!r}')
        logs = subprocess.check_output([*compose,'logs','--tail','60','server'],env=env)
        assert b'listening on ' in logs, logs
        cid = subprocess.check_output([*compose,'ps','--status','running','-q','server'],env=env,text=True).strip()
        assert cid, f'compose server not running after up --wait; logs={logs!r}'
        ok, err = probe_container_ready(cid, TOKEN, env)
        assert ok, f'compose server failed authenticated health/stats check: {err}; logs={logs!r}'
        out = subprocess.run([scripts/'recover.sh'],env=env,check=True,capture_output=True)
        assert b'nothing to recover' in out.stdout and (root/'journal').read_bytes() == (dest/'journal').read_bytes()
        assert not subprocess.check_output([*compose,'ps','--status','running','-q','server'],env=env).strip()
        # Longer than one maximum frame: start refuses, owner can keep the prefix.
        with (root/'journal').open('ab') as f:
            f.write(bytes(9 << 20))
        damaged = (root/'journal').read_bytes()
        out = subprocess.run([scripts/'recover.sh'],env=env,check=True,capture_output=True)
        assert b'recovered log_head=1' in out.stdout
        evidence, = root.glob('journal.damaged-*')
        assert evidence.read_bytes() == damaged and (root/'journal').read_bytes() == (dest/'journal').read_bytes()
        assert not subprocess.check_output([*compose,'ps','--status','running','-q','server'],env=env).strip()
    finally:
        subprocess.run([*compose,'down'],env=env,check=True)

    mode('native')
    subprocess.run([scripts / 'verify.sh'],check=True,env=env)
    before = snapshot(root)
    # Never target the host's actual launchd job in this integration test.
    # Unknown supervisor state must refuse without touching the directory;
    # an already-unloaded service must recover without an interactive prompt.
    launchctl = tools/'launchctl'
    launchctl.write_text('#!/bin/sh\nexit 1\n'); launchctl.chmod(0o755)
    native_env = dict(env,PATH=str(tools)+':'+env['PATH'])
    out = subprocess.run([scripts/'recover.sh'],env=native_env,stdin=subprocess.DEVNULL,capture_output=True)
    assert out.returncode and snapshot(root) == before
    launchctl.write_text('#!/bin/sh\nexit 113\n')
    subprocess.run([scripts/'recover.sh'],env=native_env,stdin=subprocess.DEVNULL,check=True)
    native = where / 'native-copy'
    subprocess.run([scripts/'backup.sh',native],check=True,env=env)
    failed = where/'failed-copy'
    cp.write_text('#!/bin/sh\nexit 73\n')
    out = subprocess.run([scripts/'backup.sh',failed], env=dict(env,PATH=str(tools)+':'+env['PATH']),capture_output=True)
    incomplete = Path(str(failed)+'.incomplete')
    assert out.returncode and not failed.exists() and incomplete.is_dir(), out
    # Even a complete tree must not pass under the staging suffix.
    shutil.copytree(native, incomplete, dirs_exist_ok=True)
    out = subprocess.run([scripts/'restore-check.sh',incomplete],capture_output=True,env=env)
    assert out.returncode and b'incomplete' in out.stderr, out
    out = subprocess.run([scripts/'restore.sh',incomplete,where/'not-restored'],capture_output=True,env=env)
    assert out.returncode and b'incomplete' in out.stderr and not (where/'not-restored').exists(), out
    # A good backup can be checked with a cp that would fail any attempted copy.
    subprocess.run([scripts/'restore-check.sh', native], check=True, env=dict(env, PATH=str(tools)+':'+env['PATH']))
    mode('')
    for cmd in [[scripts/'backup.sh',where/'unconfigured'], [scripts/'verify.sh']]:
        out = subprocess.run(cmd,env=dict(env,SSYNC_RUN='native'),capture_output=True)
        assert out.returncode and b'SSYNC_RUN' in out.stderr, out

    def container(mounts, options, args):
        name = f'ssync-offline-check-{os.getpid()}'
        try:
            return subprocess.run(['docker', 'run', '--rm', '--name', name, '--network', 'none',
                                   '--user', '0:0', *mounts, *options, IMAGE, *args],
                                  capture_output=True, timeout=60)
        except subprocess.TimeoutExpired:
            subprocess.run(['docker', 'rm', '-f', name], check=True)
            raise

    # Read-only source, independently writable alias. No data or directory
    # timestamp (including tmp itself) may change, even on early refusal.
    before = snapshot(root)
    for alias, temp in [(root, '/alias'), (root, '/alias/tmp'), (root / 'tmp', '/alias')]:
        r = container(['-v', f'{root}:/data:ro', '-v', f'{alias}:/alias'],
                      ['-e', f'TMPDIR={temp}'], ['verify', '--data-dir', '/data'])
        assert r.returncode and not r.stdout and b'temporary directory inside' in r.stderr, r
        assert snapshot(root) == before
    volume = subprocess.check_output(['docker', 'volume', 'create'], text=True).strip()
    try:
        r = container(['-v', f'{root}:/data:ro', '-v', f'{volume}:/data/tmp:ro', '-v', f'{volume}:/alias'],
                      ['-e', 'TMPDIR=/alias'], ['verify', '--data-dir', '/data'])
        assert r.returncode and not r.stdout and b'temporary directory inside' in r.stderr, r
        assert snapshot(root) == before
    finally:
        subprocess.run(['docker', 'volume', 'rm', volume], check=True)
    # An individual bind on the same underlying filesystem still violates the
    # journal layout. Neither a read-only check nor a start may follow it.
    for args in [[], ['verify', '--data-dir', '/data']]:
        r = container(['-v', f'{root}:/data', '-v', f'{root}/journal:/data/journal'],
                      ['-e', f'SSYNC_TOKENS={TOKEN}'], args)
        assert r.returncode and b'journal is a separate mount' in r.stdout + r.stderr, r
        assert snapshot(root) == before
    # If tmp is missing, start would recreate it on the data directory's
    # mount. Verify must not approve a layout where rename is then impossible.
    missing_tmp = where/'missing-tmp'
    shutil.copytree(root, missing_tmp)
    shutil.rmtree(missing_tmp/'tmp')
    original = snapshot(missing_tmp)
    for args in [[], ['verify', '--data-dir', '/data']]:
        r = container(['-v', f'{missing_tmp}:/data', '--tmpfs', '/data/blobs'],
                      ['-e', f'SSYNC_TOKENS={TOKEN}'], args)
        assert r.returncode and b'different filesystems' in r.stdout + r.stderr, r
        assert snapshot(missing_tmp) == original
    for alias in [root, root / 'blobs']:
        r = container(['-v', f'{root}:/data', '-v', f'{alias}:/data/tmp'],
                      ['-e', f'SSYNC_TOKENS={TOKEN}'], [])
        assert r.returncode and b'tmp is the' in r.stderr, r
        assert snapshot(root) == before
    r = container(['-v', f'{root}:/data', '--tmpfs', '/data/tmp'],
                  ['-e', f'SSYNC_TOKENS={TOKEN}'], [])
    assert r.returncode and b'different filesystems' in r.stderr, r
    assert snapshot(root) == before
    print('PASS: live LOCK refusal, backup + restore, bind aliases and cross-filesystem refusal')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='ssync-offline-') as tmp:
        check(Path(tmp).resolve())
