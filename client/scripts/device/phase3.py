"""Scoped Android native-queue and admission probes on an otherwise empty real fixture."""
import contextlib
import json
import socket
import subprocess as sp
import sys
import time
import urllib.request

import blake3
import scan
from wire import Wire

BATCH = ('POST', '/v1/blobs/batch')
LOG = ('POST', '/v1/log')
BLOB_PUT = ('PUT', '/v1/blobs/:id')
BLOB_HEAD = ('HEAD', '/v1/blobs/:id')


def rows(wire):
    return {(row['method'], row['route']): row for row in wire.evidence()}


def status(before, after, route, code):
    return after.get(route, {}).get('statuses', {}).get(str(code), 0) - \
           before.get(route, {}).get('statuses', {}).get(str(code), 0)


def requests(before, after, route):
    return after.get(route, {}).get('requests', 0) - before.get(route, {}).get('requests', 0)


def stats(port, token):
    request = urllib.request.Request(f'http://127.0.0.1:{port}/v1/stats',
                                     headers={'Authorization': 'Bearer ' + token})
    with urllib.request.urlopen(request, timeout=10) as reply:
        return json.load(reply)


def await_active(port, token, count):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        current = stats(port, token)
        if current['ops']['active_uploads'] == count:
            return current
        time.sleep(0.1)
    raise RuntimeError(f'Fixture never reported {count} active upload slots')


def throttle(run, port, wire, evidence):
    before = rows(wire)
    with contextlib.ExitStack() as partial:
        # Hold both of the real peer's per-credential upload slots before letting
        # an instrumented JNI call attempt a third. The spool objects never commit.
        for value in (11, 48):
            body = bytes([value]) * 65536
            blob = blake3.blake3(body).hexdigest()
            sock = partial.enter_context(socket.create_connection(('127.0.0.1', port), timeout=10))
            head = (f'PUT /v1/blobs/{blob} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n'
                    f'Authorization: Bearer {run.token}\r\nContent-Type: application/octet-stream\r\n'
                    f'Content-Length: {len(body)}\r\nConnection: close\r\n\r\n')
            sock.sendall(head.encode() + body[:1])
        loaded = await_active(port, run.token, 2)
        run.test('queueReportsUploadAdmissionRefusal', standalone=True)
        refused = rows(wire)
        evidence['afterRefusal'] = wire.evidence()
        assert status(before, refused, BATCH, 429) == 1
        assert requests(before, refused, BATCH) == 1, 'admission refusal was not a single answer'
        assert requests(before, refused, LOG) == 0
        hints = refused[BATCH]['retryAfterSeconds']
        assert len(hints) == 1, 'expected a single Retry-After value'
        hint, count = next(iter(hints.items()))
        delay = int(hint)
        assert count == 1 and 1 <= delay <= 30, 'unexpected fixture retry hint'
        busy = stats(port, run.token)
        assert busy['ops']['upload_rejections_total'] == loaded['ops']['upload_rejections_total'] + 1
        assert busy['blob_count'] == loaded['blob_count']
        evidence['admission'] = dict(active=loaded['ops']['active_uploads'],
                                     refused=1, retryAfterSeconds=delay, retryOwner='test controller')
        rejected_at = time.monotonic()
    await_active(port, run.token, 0)
    time.sleep(max(0, rejected_at + delay - time.monotonic()))
    evidence['admission']['retryAfterObservedSeconds'] = round(time.monotonic() - rejected_at, 3)
    run.test('queueRecoversAfterAdmissionBackoff', standalone=True)
    recovered = rows(wire)
    assert status(refused, recovered, BATCH, 200) == 1 and status(refused, recovered, LOG, 201) == 1
    assert stats(port, run.token)['blob_count'] == loaded['blob_count'] + 1
    evidence['afterBackoff'] = wire.evidence()


def scan_interrupted_queue(run, out, scanner, host):
    import ssync_ffi
    writer = ssync_ffi.Vault.open(str(host), str(host))
    writer.unlock_with_password(run.password)
    raw_key = bytes(writer.export_session_key())
    writer.lock()
    pull = out/'snapshot-phase3-queue-acknowledged'
    pull.mkdir()
    daemon_dir = '/data/data/io.acaz.ssync'
    for relative, local in [('files/phase3-queue', 'private'), ('cache/phase3-queue', 'cache')]:
        remote = f'{daemon_dir}/{relative}'
        if run.d.call('shell', f'test -d {remote} && echo present', check=False) == 'present':
            run.d.call('pull', remote, pull/local)
    assert (pull/'private/store.db').stat().st_size > 0, 'missing interrupted queue DB'
    needles = run.tmp/'phase3-needles'
    needles.write_text('phase3-first.bin\nphase3-second.bin\n' + run.token + '\n' + run.password + '\n')
    markers = [bytes((i * salt ^ 0x5a) & 255 for i in range(128)) for salt in (1, 2)]
    for path in pull.rglob('*'):
        assert not path.is_symlink(), 'unexpected symlink in queue pull'
        if path.is_file():
            scan.check_raw_key(path, raw_key)
            scan.check_patterns(path, markers, 'queue source bytes')
    result = sp.run([sys.executable, scanner, pull, '--needles-file', needles],
                    capture_output=True, timeout=30)
    scan.archive_scanner(out/'scan-phase3-queue-acknowledged.txt', [result])
    files = [p for p in pull.rglob('*') if p.is_file()]
    expected = (f'scanned {len(files)} files, {sum(p.stat().st_size for p in files)} bytes, '
                f'{len(scan.read_needles(needles))} needles under {pull}: 0 problem(s)\n')
    if result.returncode != 0 or result.stderr or result.stdout != expected.encode('utf-8'):
        raise RuntimeError('W4 did not clear the interrupted queue snapshot with exact coverage')


def exercise(run, out, scanner):
    with socket.socket() as allocate:
        allocate.bind(('127.0.0.1', 0))
        port = allocate.getsockname()[1]
    flags = ('--ops-stats',) if run.extensions else ()
    server = run.start_server(*flags, data_dir=run.tmp/'queue-server', listen=port)
    original = run.args.copy()
    wire = None
    evidence = {'passed': False}
    try:
        host = run.tmp/'queue-host'
        run.cli('init', '--server', f'http://127.0.0.1:{port}', '--token-file', run.tmp/'token',
                '--device-name', 'phase3-host-init', env=dict(run.env, SSYNC_STATE=str(host)))
        wire = Wire(port)
        run.args['url'] = f'http://10.0.2.2:{wire.server_port}'
        run.test('queueStopAfterAcknowledgement', committed=True, standalone=True)
        acked = rows(wire)
        evidence['atAcknowledgementBarrier'] = wire.evidence()
        assert status({}, acked, BATCH, 200) == 1 and requests({}, acked, BLOB_PUT) == 0
        assert requests({}, acked, LOG) == 0, 'interrupted group became visible'
        scan_interrupted_queue(run, out, scanner, host)
        run.test('queueResumeWithoutResending', standalone=True)
        resumed = rows(wire)
        evidence['afterRestart'] = wire.evidence()
        assert status(acked, resumed, BLOB_HEAD, 200) == 2, 'restart did not probe both acknowledged blobs'
        assert requests(acked, resumed, BATCH) == requests(acked, resumed, BLOB_PUT) == 0, 'restart resent ciphertext'
        assert requests(acked, resumed, LOG) == status(acked, resumed, LOG, 201) == 1, 'restart did not publish one group'
        if run.extensions:
            throttle(run, port, wire, evidence)
        evidence['passed'] = True
    finally:
        run.args = original
        try:
            if wire is not None:
                evidence['finalRoutes'] = wire.evidence()
                wire.close()
        finally:
            run.stop_server(server)
            (out/'phase3-queue-wire.json').write_text(json.dumps(evidence, indent=2) + '\n')
