#!/usr/bin/env python3
"""Fresh synthetic exact-3a94 server + real-daemon shipping-caller regressions.

SSYNC_SERVER_BIN, SSYNC_DAEMON_BIN, SSYNC_DAEMON_SHA256 (from the trusted
release build record), and SSYNC_VFS_EVIDENCE are required.
Build swift tests first. Uses only new owned roots; never kills a helper, removes
stale mounts, deploys, or joins another build. Failure roots are retained.
"""
import ast
import hashlib
import json
import os
import pathlib
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
PACKAGE = HERE.parent / 'SsyncMacApp'
DAEMON_BIN = os.environ['SSYNC_DAEMON_BIN']
TOKEN = 'caller-synthetic-token-0123456789abcdef'


def wrapper():
    """Transparent NDJSON recorder; never terminates the real child helper."""
    out = pathlib.Path(os.environ['SSYNC_VFS_CONTROL'])
    child = subprocess.Popen([DAEMON_BIN] + sys.argv[2:], stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=open(out / 'daemon.stderr', 'w'), bufsize=0)
    (out / 'daemon.pid').write_text(str(child.pid))
    lock = threading.Lock()
    methods = {}

    def record(kind, line):
        msg = json.loads(line)
        if kind == 'request':
            methods[msg['id']] = msg['method']
            msg = {k: v for k, v in msg.items() if k != 'params'}
        elif methods.get(msg.get('id')) not in ('lock', 'unmount', 'shutdown', 'status', 'mount', 'unlock_password'):
            msg = {'id': msg.get('id'), 'ok': msg.get('ok')}
        with lock, (out / 'ipc.jsonl').open('a') as f:
            f.write(json.dumps({'t': time.monotonic(), 'kind': kind, 'msg': msg}) + '\n')

    stop_input = threading.Event()

    def send():
        # Raw, interruptible pipe reads: never leave a thread holding Python's
        # buffered stdin lock at interpreter shutdown (notably Python 3.15).
        pending = b''
        while not stop_input.is_set():
            ready, _, _ = select.select([sys.stdin.fileno()], [], [], 0.1)
            if not ready:
                continue
            data = os.read(sys.stdin.fileno(), 65536)
            if not data:
                break
            pending += data
            while b'\n' in pending:
                line, pending = pending.split(b'\n', 1)
                record('request', line)
                try:
                    child.stdin.write(line + b'\n')
                    child.stdin.flush()
                except BrokenPipeError:
                    return
        # Do not close stdin/terminate the stage-owning helper on a failed caller.
    input_thread = threading.Thread(target=send)
    input_thread.start()
    for line in child.stdout:
        record('response', line)
        try:
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
        except BrokenPipeError:
            pass
    rc = child.wait()
    stop_input.set()
    input_thread.join()
    (out / 'daemon.exit').write_text(str(rc))
    sys.exit(rc)


if len(sys.argv) > 1 and sys.argv[1] == '--wrapper':
    wrapper()
    sys.exit(0)
# Required only by the runner; the --wrapper recorder never contacts a server.
SERVER_BIN = os.environ['SSYNC_SERVER_BIN']

# Reuse only the wire/client primitives, not the legacy runner or its unsafe close().
source = HERE / 'test-vfs-upload-cooldown-real.py'
tree = ast.parse(source.read_text())
tree.body = [n for n in tree.body if getattr(n, 'name', '') in
             ('free_port', 'wait_server', 'WireProxy', 'AsyncDaemonClient', 'open_stalled_upload')]
exec(compile(tree, str(source), 'exec'))

os.umask(0o077)
BASE = pathlib.Path(os.environ['SSYNC_VFS_EVIDENCE']).resolve()
BASE.mkdir(parents=True, exist_ok=True)
hashes = {}
for binary, expected in (
    (SERVER_BIN, 'cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e'),
    (DAEMON_BIN, os.environ['SSYNC_DAEMON_SHA256']),
):
    hashes[binary] = hashlib.sha256(pathlib.Path(binary).read_bytes()).hexdigest()
    if hashes[binary] != expected:
        raise SystemExit(f'unverified binary: {binary}')
(BASE / 'binary-hashes.json').write_text(json.dumps(hashes, indent=2))


def run(scenario):
    log = BASE / scenario
    log.mkdir(exist_ok=False)
    root = pathlib.Path(tempfile.mkdtemp(prefix='vxr3.', dir='/private/tmp'))
    for name in ('mnt', 'srv', 'st'):
        (root / name).mkdir()
    mnt = root / 'mnt'
    (log / 'root.txt').write_text(str(root))
    launcher = log / 'daemon-wrapper'
    launcher.write_text('#!/bin/sh\nexec ' + json.dumps(sys.executable) + ' ' +
                        json.dumps(str(pathlib.Path(__file__).resolve())) + ' --wrapper "$@"\n')
    launcher.chmod(0o700)
    ops = root / 'ops.toml'
    ops.write_text('[limits]\nrequests_per_second=1000\nrequest_burst=1000\n'
                   'global_requests_per_second=1000\nglobal_request_burst=1000\n'
                   'uploads_per_credential=1\nuploads_global=1\n')
    port = free_port()
    env = os.environ.copy()
    env['SSYNC_TOKENS'] = TOKEN
    server = subprocess.Popen([SERVER_BIN, '--listen', f'127.0.0.1:{port}',
        '--data-dir', str(root / 'srv'), '--enable-limits', '--audit-json',
        '--ops-config-file', str(ops)], env=env,
        stdout=open(log / 'server.stdout', 'w'), stderr=open(log / 'server.stderr', 'w'))
    proxy = None
    stalled = None
    caller = None
    success = False

    def mounted():
        return [r for r in subprocess.check_output(['/sbin/mount'], text=True).splitlines()
                if f' on {mnt} (' in r]

    try:
        wait_server(port, server)
        proxy = WireProxy(port)
        env.update(SSYNC_VFS_CALLER_E2E='1', SSYNC_MAC_DAEMON=str(launcher),
            SSYNC_VFS_SCENARIO=scenario, SSYNC_VFS_CONTROL=str(log),
            SSYNC_VFS_SERVER_URL=f'http://127.0.0.1:{proxy.port}', SSYNC_VFS_SERVER_TOKEN=TOKEN,
            SSYNC_VFS_MOUNT_PATH=str(mnt), SSYNC_VFS_STATE_DIR=str(root / 'st'))
        command = ['swift', 'test', '--skip-build', '--package-path', str(PACKAGE),
                   '--scratch-path', str(BASE / 'build'), '--filter', 'RealVfsTeardownCallerTests']
        (log / 'command.json').write_text(json.dumps(command))
        caller = subprocess.Popen(command, env=env, stdout=open(log / 'swift.stdout', 'w'),
                                  stderr=open(log / 'swift.stderr', 'w'))
        deadline = time.monotonic() + 90
        while caller.poll() is None:
            assert time.monotonic() < deadline, 'caller deadline: helper retained, no forced termination'
            if (log / 'mounted').exists() and not (log / 'contended').exists():
                assert mounted(), 'must be a real fresh NFS mount'
                (log / 'mount-live.txt').write_text('\n'.join(mounted()))
                stalled = open_stalled_upload(port)
                (log / 'contended').touch()
            if stalled:
                release = ((log / 'release').exists() if scenario == 'recovery' else
                           any(e['kind'] == '429_rx' for e in proxy.snapshot_events()))
                if release:
                    stalled.close()
                    stalled = None
                    (log / 'released').touch()
            time.sleep(0.01)
        (log / 'swift.exit').write_text(str(caller.returncode))
        assert caller.returncode == 0, f'{scenario}: Swift tests failed'
        for stream in ('swift.stdout', 'swift.stderr'):
            assert 'Fatal Python error:' not in (log / stream).read_text(), stream
        assert not mounted()
        assert (log / 'daemon.exit').read_text() == '0'
        events = proxy.snapshot_events()
        denied = [e for e in events if e['kind'] == '429_rx']
        assert len(denied) >= (2 if scenario == 'recovery' else 1)
        gaps = []
        for denial in denied:
            writes = [e for e in events if e['kind'] == 'req' and e['t'] > denial['t']
                      and e['method'] not in ('GET', 'HEAD', 'OPTIONS')]
            assert writes
            gap = writes[0]['t'] - denial['t']
            assert gap >= float(denial['retry_after']), gap
            gaps.append(gap)
        ipc = [json.loads(line) for line in (log / 'ipc.jsonl').read_text().splitlines()]
        requests = [e for e in ipc if e['kind'] == 'request']
        locks = [e for e in requests if e['msg']['method'] == 'lock']
        assert len(locks) >= 2
        if scenario == 'termination':
            assert not any(e['msg']['method'] == 'unmount' for e in requests)
        floors = []
        for response in ipc:
            error = response['msg'].get('error') or {}
            floor = error.get('retry_after_ms')
            if response['kind'] != 'response' or floor is None:
                continue
            if not any(e['msg']['id'] == response['msg'].get('id') for e in locks):
                continue # unmount -> first lock may return cached Busy without any wire write
            following = [e for e in requests if e['t'] > response['t']]
            # Only an immediate lock retry belongs to this bounded caller attempt.
            # A later recovery/status/auth cycle may issue a first lock during cooldown;
            # the daemon answers cached Busy without a wire write (checked above).
            if following and following[0]['msg']['method'] == 'lock':
                gap = (following[0]['t'] - response['t']) * 1000
                assert gap >= floor, (gap, floor)
                floors.append({'floor_ms': floor, 'gap_ms': gap})
        assert floors, 'must observe Busy IPC and retry'

        # Independent helper and real NFS readback prove staged data survived teardown.
        readback = AsyncDaemonClient(str(root / 'st'))
        assert readback.call('unlock_password', {'password': 'caller-test-password'})['ok']
        assert readback.call('mount', {'mount_path': str(mnt), 'mount_mode': 'folder'})['ok']
        assert mounted()
        reads = []
        for name in ('staged_nobusy.bin', 'staged_busy.bin'):
            data = (mnt / name).read_bytes()
            assert data == bytes([0x77]) * 2048
            reads.append({'name': name, 'bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()})
        assert readback.call('unmount', {})['ok']
        assert not mounted()
        assert readback.call('lock', {})['ok']
        assert readback.call('shutdown', {})['ok']
        assert readback.proc.wait(timeout=10) == 0
        result = dict(scenario=scenario, root=str(root), denials=len(denied), wire_gaps=gaps,
                      ipc_floors=floors, readback=reads, daemon_exit=0, readback_exit=0, swift_exit=0)
        (log / 'result.json').write_text(json.dumps(result, indent=2))
        print(json.dumps(result), flush=True)
        success = True
    finally:
        if stalled:
            stalled.close()
        if proxy:
            (log / 'wire.jsonl').write_text(''.join(json.dumps(e) + '\n' for e in proxy.snapshot_events()))
        (log / 'mount-final.txt').write_text('\n'.join(mounted()))
        if success:
            proxy.close()
            server.terminate() # only the exact owned server PID, after all helpers exited cleanly
            rc = server.wait(timeout=10)
            (log / 'server.exit').write_text(str(rc))
            assert rc == 0
            # Only this invocation's mkdtemp root, after successful readback,
            # clean helper/server exits and a fresh mount-table safety check.
            if mounted():
                raise RuntimeError(f'refusing cleanup of mounted owned root: {root}')
            shutil.rmtree(root)
            (log / 'root-cleaned.txt').write_text(str(root))
        else:
            print(f'FAILURE retained owned root {root}, server PID {server.pid}; no helper killed', file=sys.stderr)


for scenario in ('lock', 'termination', 'recovery'):
    run(scenario)
