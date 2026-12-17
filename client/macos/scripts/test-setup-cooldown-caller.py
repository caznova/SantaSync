#!/usr/bin/env python3
"""Maintained real-wire gate for the shipping macOS Join/Create setup caller.

Build the probe and daemon first; provide the exact 3a94 server as argv[1].
The fixture uses fresh loopback servers and synthetic credentials, logs no headers,
parameters, bodies, or credentials, and refuses to forward any setup mutation.
"""
import hashlib
import http.client
import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SERVER = pathlib.Path(sys.argv[1]).resolve()
DAEMON = pathlib.Path(sys.argv[2]).resolve()
PROBE = pathlib.Path(sys.argv[3]).resolve()
EVIDENCE = pathlib.Path(sys.argv[4]).resolve()
EXPECTED_SERVER_SHA = 'cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e'
assert hashlib.sha256(SERVER.read_bytes()).hexdigest() == EXPECTED_SERVER_SHA
EVIDENCE.mkdir(parents=True, exist_ok=True)


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


class Fixture:
    def __init__(self, root, tag):
        self.root = root
        self.tag = tag
        self.primary = 'synthetic-bearer-primary-0123456789abcdef'
        self.other = 'synthetic-bearer-other-abcdef0123456789'
        self.token_file = root / f'{tag}.tokens'
        self.token_file.write_text('ssync-named-tokens 1\nrevision 1\n'
                                   f'primary rw {self.primary}\nother rw {self.other}\n')
        self.token_file.chmod(0o600)
        self.ops = root / f'{tag}.toml'
        self.ops.write_text('[limits]\nrequests_per_second=1\nrequest_burst=1\n'
                            'global_requests_per_second=100\nglobal_request_burst=100\n')
        self.data = root / f'{tag}.data'
        self.data.mkdir(mode=0o700)
        self.port = free_port()
        self.log = (root / f'{tag}.server.log').open('w+')
        self.proc = subprocess.Popen([str(SERVER), '--data-dir', str(self.data), '--listen',
            f'127.0.0.1:{self.port}', '--named-tokens-file', str(self.token_file),
            '--enable-limits', '--audit-json', '--ops-config-file', str(self.ops)],
            stdout=self.log, stderr=subprocess.STDOUT)
        self.wait_healthy()
        self.proxy = WireProxy(self.port)

    def wait_healthy(self):
        end = time.monotonic() + 8
        while time.monotonic() < end:
            if self.proc.poll() is not None:
                self.log.flush()
                self.log.seek(0)
                raise AssertionError(f'synthetic exact server exited before healthy: {self.log.read()}')
            conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=.2)
            try:
                conn.request('GET', '/v1/health')
                if conn.getresponse().status == 200:
                    return
            except OSError:
                pass
            finally:
                conn.close()
            time.sleep(.03)
        raise AssertionError('synthetic exact server health timeout')

    def prime(self, path, bearer):
        conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=3)
        try:
            conn.request('GET', path, headers={'Authorization': 'Bearer ' + bearer})
            status = conn.getresponse().status
            assert status in (200, 404), (path, status)
        finally:
            conn.close()
        return status

    def close(self):
        self.proxy.close()
        self.proc.terminate()
        assert self.proc.wait(timeout=5) == 0
        self.log.close()


class WireProxy:
    def __init__(self, upstream_port):
        self.upstream_port = upstream_port
        self.events = []
        self.active = 'setup'
        self.prime_path = '/v1/stats'
        self.primed = False
        self.lock = threading.Lock()
        owner = self
        class Handler(BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'
            def log_message(self, *args):
                pass
            def do_GET(self):
                # The only client operations admitted are the setup reads exercised here.
                if self.path not in ('/v1/stats', '/v1/vault'):
                    owner.record('blocked_route', self.command, self.path, 0)
                    self.send_error(599)
                    return
                auth = self.headers.get('Authorization', '')
                conn = http.client.HTTPConnection('127.0.0.1', owner.upstream_port, timeout=5)
                try:
                    with owner.lock:
                        should_prime = not owner.primed and owner.active == 'first'
                        if should_prime:
                            owner.primed = True
                    if should_prime:
                        conn.request('GET', owner.prime_path, headers={'Authorization': auth})
                        prime_response = conn.getresponse()
                        prime_status = prime_response.status
                        prime_response.read()
                        assert prime_status in (200, 404), prime_status
                    conn.request('GET', self.path, headers={'Authorization': auth})
                    response = conn.getresponse()
                    body = response.read()
                    status = response.status
                    retry = response.getheader('Retry-After')
                    try:
                        error_code = json.loads(body).get('error', {}).get('code')
                    except (ValueError, AttributeError):
                        error_code = None
                    with owner.lock:
                        owner.events.append({'label': owner.active, 'method': 'GET', 'path': self.path,
                                             'status': status, 'retryAfter': retry, 'code': error_code,
                                             'monotonic': time.monotonic()})
                    self.send_response(status)
                    for key in ('Content-Type', 'Retry-After'):
                        value = response.getheader(key)
                        if value is not None:
                            self.send_header(key, value)
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                finally:
                    conn.close()
            def do_POST(self): self.deny_mutation()
            def do_PUT(self): self.deny_mutation()
            def do_DELETE(self): self.deny_mutation()
            def deny_mutation(self):
                owner.record('blocked_mutation', self.command, self.path, 0)
                self.send_error(599)
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = f'http://127.0.0.1:{self.server.server_port}'

    def record(self, label, method, path, status):
        with self.lock:
            self.events.append({'label': label, 'method': method, 'path': path, 'status': status})

    def set_label(self, label):
        with self.lock:
            self.active = label

    def snapshot(self):
        with self.lock:
            return list(self.events)

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


def run_probe(fixture, evidence, scenario, other_fixture=None):
    env = dict(os.environ, SSYNC_MAC_DAEMON=str(DAEMON), SSYNC_SETUP_URL=fixture.proxy.url,
        SSYNC_SETUP_TOKEN=fixture.primary, SSYNC_SETUP_OTHER_TOKEN=fixture.other,
        SSYNC_SETUP_OTHER_URL=other_fixture.proxy.url if other_fixture else fixture.proxy.url,
        SSYNC_SETUP_STATE=str(fixture.root / f'{scenario}.state'), SSYNC_SETUP_SCENARIO=scenario)
    proc = subprocess.Popen([str(PROBE)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    output = []
    for line in proc.stdout:
        event = json.loads(line)
        output.append(event)
        if event.get('event') == 'begin':
            fixture.proxy.set_label(event['label'])
            if other_fixture:
                other_fixture.proxy.set_label(event['label'])
    stderr = proc.stderr.read()
    rc = proc.wait(timeout=20)
    assert rc == 0, f'{scenario} real setup caller failed ({rc}): {stderr[-1000:]}'
    for secret in (fixture.primary, fixture.other, 'synthetic-only-password'):
        assert secret not in json.dumps(output) and secret not in stderr
    return output


def action_events(events, name):
    return [event for event in events if event.get('label') == name]


def verify(events, wire, scenario):
    ipc = [(e['label'], e['method']) for e in events if e.get('event') == 'ipc' and e['method'] != 'probe']
    labels = list(dict.fromkeys(e['label'] for e in events if e.get('event') == 'end'))
    for label in labels:
        assert any(e.get('event') == 'end' and e['label'] == label and e['setup'] and e['notConfigured'] and not e['busy']
                   for e in events), f"{scenario} {label}: {[e for e in events if e.get('label') == label]}"
    first = [e for e in wire if e.get('label') == 'first']
    assert len(first) == 1 and first[0]['status'] == 429 and first[0]['retryAfter'] == '1' \
        and first[0]['code'] == 'rate_limited', first
    assert any(e.get('event') == 'end' and e['label'] == 'first' and e['rateLimited'] for e in events)
    assert not [e for e in wire if e.get('label') in ('sameJoin', 'sameCreate')]
    assert ('sameJoin', 'join') not in ipc and ('sameCreate', 'create') not in ipc
    assert not any(e.get('label') == 'slashJoin' and e['status'] for e in wire)
    if scenario == 'forward':
        assert not any(e.get('label') == 'v1Create' and e['status'] for e in wire)
        assert ('slashJoin', 'join') not in ipc and ('v1Create', 'create') not in ipc
        assert len([e for e in wire if e.get('label') == 'otherBearer' and e['status'] == 404]) == 1
        assert len([e for e in wire if e.get('label') == 'otherEndpoint' and e['status'] == 404]) == 1
        assert any(e.get('event') == 'end' and e['label'] == 'eligible' and not e['rateLimited'] for e in events)
        eligible = [e for e in wire if e.get('label') == 'eligible']
        assert len(eligible) == 1 and eligible[0]['status'] == 404
        assert eligible[0]['monotonic'] - first[0]['monotonic'] >= 1.0
        assert not [e for e in wire if e.get('label') == 'idle'], 'no automatic request is allowed during idle'
    else:
        assert ('slashJoin', 'join') not in ipc
    assert not [e for e in wire if e.get('label') in ('blocked_route', 'blocked_mutation')]


def main():
    # Preserve only sanitized receipts in the requested evidence folder. Fixture roots,
    # synthetic credentials, state, and all server files are deleted on every exit.
    with tempfile.TemporaryDirectory(prefix='ssync-mf1-r3-', dir='/private/tmp') as tmp:
        root = pathlib.Path(tmp)
        summaries = []
        for scenario in ('forward', 'reverse'):
            primary = Fixture(root, scenario + '-primary')
            independent = Fixture(root, scenario + '-independent') if scenario == 'forward' else None
            try:
                primary.proxy.prime_path = '/v1/stats' if scenario == 'forward' else '/v1/vault'
                primed = 'first caller request primes then observes real rate limit'
                events = run_probe(primary, EVIDENCE, scenario, independent)
                wire = primary.proxy.snapshot() + (independent.proxy.snapshot() if independent else [])
                verify(events, wire, scenario)
                if scenario == 'forward':
                    assert len([e for e in wire if e.get('label') == 'slashJoin']) == 0
                    assert len([e for e in wire if e.get('label') == 'v1Create']) == 0
                    assert len([e for e in wire if e.get('label') == 'otherBearer' and e['status'] == 404]) == 1
                    assert len([e for e in wire if e.get('label') == 'otherEndpoint' and e['status'] == 404]) == 1
                selected = {'scenario': scenario, 'initialPrimeStatus': primed,
                    'wire': wire, 'ipc': [{'label': e['label'], 'method': e['method']} for e in events if e.get('event') == 'ipc'],
                    'caller': [e for e in events if e.get('event') in ('end', 'shutdown', 'idle')]}
                summaries.append(selected)
                (EVIDENCE / f'{scenario}.json').write_text(json.dumps(selected, indent=2) + '\n')
            finally:
                if independent:
                    independent.close()
                primary.close()
        (EVIDENCE / 'result.json').write_text(json.dumps({'result': 'PASS', 'scenarios': summaries}, indent=2) + '\n')
        print(json.dumps({'result': 'PASS', 'scenarios': [s['scenario'] for s in summaries]}))


if __name__ == '__main__':
    main()
