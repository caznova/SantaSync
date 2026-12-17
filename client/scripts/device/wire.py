"""Loopback transport tap. All protocol responses (ciphertext and headers) come from the real server.

Withhold a pin request *before* forwarding it. Earlier blobs have been consumed by the client;
the blocked one has sent zero bytes. For sync, cut halfway through a real log-page response.
"""
import http.client
import json
import re
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread, Event, Lock
from collections import Counter

class Cut:
    def __init__(self, path, skip, method):
        self.path, self.skip, self.method = path, skip, method
        self._ack_threshold = skip
        self.acked = set()
        self.blocked, self.closed = Event(), Event()

    @property
    def ack_threshold(self):
        # PUT cuts count distinct ACKs against the arm-time value, not the
        # mutable GET/POST request countdown.
        return self._ack_threshold

class Wire(ThreadingHTTPServer):
    def __init__(self, upstream, requests_per_second=None, *, min_interval=0):
        super().__init__(('127.0.0.1', 0), Reader)
        self.upstream = upstream
        # One pacing gate, two spellings: the fixture writer may be capped by a
        # request rate (requests_per_second) or by a minimum interval between
        # requests (min_interval). Read at pace() time so tests can raise
        # min_interval after construction. The phone's own tap stays unpaced so
        # its request pressure is not distorted.
        self.min_interval = min_interval or (1 / requests_per_second if requests_per_second else 0)
        self.next_request = 0.0
        self.pace_lock = Lock()
        # Optional managed-store surface (protocol §11): when set, /v2/managed/
        # requests go to a separate managed-only server while /v1 keeps the
        # ordinary upstream. The client sees one origin, exactly as if the
        # managed router were mounted beside /v1 on the same deployment.
        self.managed_upstream = None
        self.cut = None
        self.lock = Lock()
        self.blobs = Counter()
        self.blob_bytes = 0
        self.upload_attempts = Counter()
        self.upload_replies = Counter()
        self.upload_refusals = Counter()
        self.transfer_routes = Counter()
        self.auth_requests = 0
        self.checkpoint_gets = 0
        # Every /v2/managed/ request the phone made, in order: path, parsed
        # reclaim request id, reply status and the (small, hex-only) reply
        # body. Ids and manifests only, never credentials or fixture data.
        self.managed = []
        # Content-free request accounting. Dynamic blob identifiers are normalized.
        self.routes = Counter()
        self.request_bytes = Counter()
        self.response_bytes = Counter()
        self.statuses = Counter()
        self.retry_after = Counter()
        self.thread = Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    def pace(self):
        if self.min_interval:
            with self.pace_lock:
                time.sleep(max(0.0, self.next_request - time.monotonic()))
                self.next_request = time.monotonic() + self.min_interval

    # Fixture-writer pacing call sites use the historical name; same single gate.
    def pace_fixture_writer(self):
        self.pace()

    def managed_requests(self, start=0):
        with self.lock:
            return list(self.managed[start:])

    @staticmethod
    def route(path):
        path = path.split('?', 1)[0]
        return re.sub(r'(?<=/)[0-9a-fA-F]{64}(?=/|$)', ':id', path)

    def record(self, method, path, status, sent=0, received=0, retry_after=None):
        route = self.route(path)
        with self.lock:
            key = (method, route)
            self.routes[key] += 1
            self.statuses[(method, route, status)] += 1
            self.request_bytes[key] += sent
            self.response_bytes[key] += received
            if status == 429 and retry_after and re.fullmatch(r'[0-9]{1,10}', retry_after):
                self.retry_after[(method, route, retry_after)] += 1

    def evidence(self):
        with self.lock:
            return [dict(method=method, route=route, requests=self.routes[(method, route)],
                         statuses={str(code): count for (m, r, code), count in self.statuses.items()
                                   if m == method and r == route},
                         requestBytes=self.request_bytes[(method, route)],
                         responseBytes=self.response_bytes[(method, route)],
                         retryAfterSeconds={value: count for (m, r, value), count in self.retry_after.items()
                                            if m == method and r == route})
                    for method, route in sorted(self.routes)]

    def close(self):
        self.disarm()
        self.shutdown()
        self.server_close()
        self.thread.join()

    def arm(self, prefix, skip, method=None):
        with self.lock:
            assert self.cut is None
            self.cut = Cut(prefix, skip, method)
            return self.cut

    def disarm(self):
        with self.lock:
            if self.cut:
                self.cut.closed.set()
            self.cut = None

class Reader(BaseHTTPRequestHandler):
    # PROTOCOL.md section 3: replies are HTTP/1.1 (the client refuses others). One request per
    # connection, as before, so every reply also says Connection: close.
    protocol_version = 'HTTP/1.1'

    def handle_one_request(self):
        # Also when no reply is sent (server stopped, cut armed): close like a broken network,
        # never hold the connection open waiting for a second request.
        super().handle_one_request()
        self.close_connection = True

    def end_headers(self):
        self.send_header('Connection', 'close')
        super().end_headers()

    def log_message(self, *args):
        pass  # Never log credentials or URLs.

    def forwarded_headers(self):
        # Forward end-to-end protocol fields, not hop-by-hop framing. In
        # particular, log appends must keep the record ID and expected head.
        if self.headers.get('Authorization'):
            with self.server.lock:
                self.server.auth_requests += 1
        self.server.pace()
        return {k: v for k, v in self.headers.items()
                if k.lower() in ('authorization', 'accept', 'accept-encoding', 'content-type',
                                 'range', 'if-match', 'if-none-match') or k.lower().startswith('x-ssync-')}

    def do_HEAD(self):
        if not (self.path.startswith('/v1/') or self.path.startswith('/v2/')):
            self.send_error(404)
            return
        managed = self.path.startswith('/v2/managed/')
        upstream = self.server.managed_upstream if managed else self.server.upstream
        conn = http.client.HTTPConnection('127.0.0.1', upstream, timeout=60)
        try:
            conn.request('HEAD', self.path, headers=self.forwarded_headers())
            r = conn.getresponse()
            r.read()
            if self.path.startswith('/v1/blobs/'):
                with self.server.lock:
                    self.server.transfer_routes['HEAD blob', r.status] += 1
            self.send_response(r.status)
            for k, v in r.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding'):
                    self.send_header(k, v)
            self.end_headers()
            self.server.record('HEAD', self.path, r.status, retry_after=r.getheader('Retry-After'))
        except (OSError, http.client.HTTPException):
            self.server.record('HEAD', self.path, 'transport-error')
        finally:
            conn.close()

    def do_GET(self):
        server = self.server
        # The GC plan report routes (/v2/gc/plans/...) belong to the maintenance
        # phase's declared flow, exactly like the checkpoint routes below.
        if not (self.path.startswith('/v1/') or self.path.startswith('/v2/')):
            self.send_error(404)
            return
        headers = self.forwarded_headers()
        block = None
        entry = None
        with server.lock:
            if self.path.startswith('/v1/checkpoint'): server.checkpoint_gets += 1
            if self.path.startswith('/v2/managed/'):
                entry = dict(method='GET', path=self.path, request=None, status=None, response=None)
                server.managed.append(entry)
            cut = server.cut
            if cut and cut.method in (None, "GET") and self.path.startswith(cut.path):
                if cut.skip:
                    cut.skip -= 1
                else:
                    block = cut
        if block and block.path.startswith('/v1/blobs/'):
            # Intentional pre-forward cut: count the attempted route with zero
            # response bytes so wire evidence can distinguish it from no request.
            server.record('GET', self.path, 'withheld')
            block.blocked.set()
            block.closed.wait(300)
            return
        upstream = server.managed_upstream if entry is not None else server.upstream
        conn = http.client.HTTPConnection('127.0.0.1', upstream, timeout=60)
        try:
            conn.request('GET', self.path, headers=headers)
            r = conn.getresponse()
            body = r.read()
            if entry is not None:
                entry['status'] = r.status
                entry['response'] = body.decode(errors='replace')
            self.send_response(r.status)
            for k, v in r.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                    self.send_header(k, v)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            if block:
                if r.status != 200 or len(body) <= 28: raise RuntimeError('Expected a nonempty real log frame')
                partial = body[:len(body)//2]
                self.wfile.write(partial); self.wfile.flush()
                server.record('GET', self.path, 'withheld', received=len(partial))
                block.blocked.set()
                block.closed.wait(300)
                return
            self.wfile.write(body)
            server.record('GET', self.path, r.status, received=len(body), retry_after=r.getheader('Retry-After'))
            if self.path.startswith('/v1/blobs/') and r.status == 200:
                with server.lock:
                    server.blobs[self.path] += 1
                    server.blob_bytes += len(body)
        except (OSError, http.client.HTTPException):
            # An offline peer or disconnected client gets no synthetic protocol reply.
            server.record('GET', self.path, 'transport-error')
        finally:
            conn.close()

    # The maintenance phase drives the plan flow from the phone (create, seal),
    # so these mutating routes are forwarded exactly like the reads: real bytes
    # in, real reply back. The managed sweep routes (§11) are forwarded the same
    # way; an armed cut on a reclaim withholds the reply *after* the server has
    # answered, so the durable fact exists while the caller saw a broken network.
    def do_POST(self):
        managed = self.path.startswith('/v2/managed/')
        # Forward every v1 protocol POST, including blobs/batch, blobs/fetch-batch,
        # blobs/missing and log. This proxy targets only the disposable local fixture.
        client_post = self.path.startswith('/v1/')
        if not (self.path.startswith('/v2/gc/plans') or managed or client_post):
            self.send_error(404)
            return
        headers = self.forwarded_headers()
        length = int(self.headers.get('Content-Length', 0) or 0)
        body = self.rfile.read(length) if length else b''
        block = None
        entry = None
        with self.server.lock:
            request = None
            if managed and self.path.endswith('/reclaim'):
                try: request = json.loads(body).get('request_id')
                except ValueError: pass
            if managed:
                entry = dict(method='POST', path=self.path, request=request,
                             status=None, response=None)
                self.server.managed.append(entry)
            cut = self.server.cut
            if cut and cut.method in (None, 'POST') and self.path.startswith(cut.path):
                if cut.skip:
                    cut.skip -= 1
                else:
                    block = cut
        upstream = self.server.managed_upstream if managed else self.server.upstream
        conn = http.client.HTTPConnection('127.0.0.1', upstream, timeout=60)
        try:
            conn.request('POST', self.path, body=body, headers=headers)
            r = conn.getresponse()
            data = r.read()
            transfer = self.path in {'/v1/blobs/batch', '/v1/blobs/fetch-batch', '/v1/blobs/missing', '/v1/log'}
            if transfer:
                with self.server.lock: self.server.transfer_routes['POST ' + self.path, r.status] += 1
            if entry is not None:
                entry['status'] = r.status
                entry['response'] = data.decode(errors='replace')
            if block:
                # Executed upstream: the receipt is durable before this socket
                # closes without a byte of reply. Exactly the lost-reply window
                # the journaled request id exists for; no fake response involved.
                # Dropping the socket at once (not parking it) lets the client's
                # transport retries play out fast while every reply is withheld.
                self.server.record('POST', self.path, 'withheld', sent=len(body))
                block.blocked.set()
                return
            self.send_response(r.status)
            for k, v in r.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                    self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            self.server.record('POST', self.path, r.status, sent=len(body), received=len(data),
                               retry_after=r.getheader('Retry-After'))
        except (OSError, http.client.HTTPException):
            self.server.record('POST', self.path, 'transport-error', sent=len(body))
        finally:
            conn.close()

    def do_PUT(self):
        if not (self.path.startswith('/v1/') or self.path.startswith('/v2/')):
            self.send_error(404)
            return
        length = int(self.headers.get('Content-Length', 0) or 0)
        body = self.rfile.read(length) if length else b''
        managed = self.path.startswith('/v2/managed/')
        is_blob = self.path.startswith('/v1/blobs/')
        with self.server.lock:
            cut = self.server.cut
            upload_cut = cut if is_blob and cut and cut.method == 'PUT' and self.path.startswith(cut.path) else None
            block = upload_cut and len(upload_cut.acked) >= upload_cut.ack_threshold
            if is_blob: self.server.upload_attempts[self.path] += 1
        if block:
            # Never forward these bytes. The preceding acknowledged window is real; the
            # client's resumability must be grounded in its durable progress, not this cut.
            self.server.record('PUT', self.path, 'withheld')
            upload_cut.blocked.set()
            upload_cut.closed.wait(300)
            return
        upstream = self.server.managed_upstream if managed else self.server.upstream
        conn = http.client.HTTPConnection('127.0.0.1', upstream, timeout=60)
        try:
            conn.request('PUT', self.path, body=body, headers=self.forwarded_headers())
            r = conn.getresponse()
            data = r.read()
            if is_blob:
                with self.server.lock:
                    self.server.upload_replies[self.path, r.status] += 1
                    if r.status == 429:
                        try: code = json.loads(data).get('error', {}).get('code')
                        except (ValueError, AttributeError): code = None
                        self.server.upload_refusals[code if code in ('upload_busy', 'rate_limited') else 'other'] += 1
                    if upload_cut and 200 <= r.status < 300: upload_cut.acked.add(self.path)
            self.send_response(r.status)
            for k, v in r.getheaders():
                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                    self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            self.server.record('PUT', self.path, r.status, sent=len(body), received=len(data),
                               retry_after=r.getheader('Retry-After'))
        except (OSError, http.client.HTTPException):
            self.server.record('PUT', self.path, 'transport-error', sent=len(body))
        finally:
            conn.close()
