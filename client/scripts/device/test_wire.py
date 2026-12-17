from contextlib import closing
import http.client
import json
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from wire import Wire


class Upstream(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def _reply(self):
        self.server.seen_headers = self.headers
        self.server.seen_times.append(time.monotonic())
        length = int(self.headers.get('Content-Length', '0'))
        body = self.rfile.read(length) if length else b''
        if self.path == '/v1/blobs/' + 'c' * 64:
            self.close_connection = True
            return
        if getattr(self.server, 'throttle_uploads', False) and self.command == 'PUT':
            self.server.put_count += 1
            busy = self.server.put_count <= 2
            payload = b'{"error":{"code":"upload_busy"}}' if busy else b''
            self.send_response(429 if busy else 201)
            if busy:
                self.send_header('Retry-After', '1')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        payload = b'ok:' + body
        self.send_response(429 if self.path == '/v1/busy' else 200)
        if self.path == '/v1/busy': self.send_header('Retry-After', '1')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(payload)

    do_GET = _reply
    do_HEAD = _reply
    do_POST = _reply
    do_PUT = _reply

    def log_message(self, *args):
        pass


class WireTests(unittest.TestCase):
    def setUp(self):
        self.upstream = ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
        self.upstream.seen_times = []
        self.thread = threading.Thread(target=self.upstream.serve_forever, daemon=True)
        self.thread.start()
        self.wire = Wire(self.upstream.server_port)

    def tearDown(self):
        self.wire.close()
        self.upstream.shutdown()
        self.upstream.server_close()
        self.thread.join()

    def request(self, method, path, body=b'', headers=None):
        with closing(http.client.HTTPConnection('127.0.0.1', self.wire.server_port, timeout=5)) as conn:
            conn.request(method, path, body=body, headers={'Content-Length': str(len(body)), **(headers or {})})
            response = conn.getresponse()
            return response.status, response.read()

    def test_forwards_phase3_v1_routes_and_counts_normalized_wire(self):
        for path in ('/v1/blobs/batch', '/v1/blobs/fetch-batch', '/v1/blobs/missing', '/v1/log'):
            status, body = self.request('POST', path, b'payload')
            self.assertEqual((status, body), (200, b'ok:payload'))
        status, body = self.request('PUT', '/v1/blobs/' + 'a' * 64, b'ciphertext')
        self.assertEqual((status, body), (200, b'ok:ciphertext'))
        status, body = self.request('HEAD', '/v1/blobs/' + 'b' * 64)
        self.assertEqual((status, body), (200, b''))

        evidence = {(row['method'], row['route']): row for row in self.wire.evidence()}
        self.assertEqual(evidence[('POST', '/v1/blobs/batch')]['requestBytes'], 7)
        self.assertEqual(evidence[('POST', '/v1/blobs/fetch-batch')]['responseBytes'], 10)
        self.assertEqual(evidence[('POST', '/v1/blobs/missing')]['statuses'], {'200': 1})
        self.assertEqual(evidence[('POST', '/v1/log')]['requests'], 1)
        self.assertEqual(evidence[('PUT', '/v1/blobs/:id')]['requestBytes'], 10)
        self.assertEqual(evidence[('HEAD', '/v1/blobs/:id')]['statuses'], {'200': 1})
        self.assertEqual(sum(self.wire.blobs.values()), 0)

    def test_forwards_conditional_write_headers_without_exporting_them(self):
        headers = {'Authorization': 'Bearer test-credential', 'X-Ssync-Record-Id': 'a' * 64,
                   'X-Ssync-Expect-Head': '37', 'If-Match': '"test-etag"', 'Connection': 'keep-alive'}
        self.assertEqual(self.request('POST', '/v1/log', b'test', headers), (200, b'ok:test'))
        for key, value in headers.items():
            self.assertEqual(self.upstream.seen_headers.get(key), None if key == 'Connection' else value)
        self.assertEqual(self.wire.auth_requests, 1)
        self.assertNotIn('test-credential', json.dumps(self.wire.evidence()))
        self.assertNotIn('a' * 64, json.dumps(self.wire.evidence()))

    def test_post_cut_skips_then_withholds_committed_reply(self):
        cut = self.wire.arm('/v1/log', 1)
        self.assertEqual(self.request('POST', '/v1/log', b'first'), (200, b'ok:first'))
        self.assertFalse(cut.blocked.is_set())
        with self.assertRaises(http.client.RemoteDisconnected):
            self.request('POST', '/v1/log', b'next')
        self.assertTrue(cut.blocked.wait(1))
        row, = self.wire.evidence()
        self.assertEqual(row['statuses'], {'200': 1, 'withheld': 1})
        self.assertEqual(row['requestBytes'], 9)

    def test_reports_retry_after_and_transport_failure_separately(self):
        self.assertEqual(self.request('POST', '/v1/busy', b'test'), (429, b'ok:test'))
        with self.assertRaises(http.client.RemoteDisconnected):
            self.request('PUT', '/v1/blobs/' + 'c' * 64, b'test')
        busy, offline = self.wire.evidence()
        self.assertEqual(busy['retryAfterSeconds'], {'1': 1})
        self.assertEqual(offline['statuses'], {'transport-error': 1})
        self.assertEqual(offline['requestBytes'], 4)

    def test_put_cut_requires_four_successes_not_attempts_and_preserves_429(self):
        self.upstream.throttle_uploads = True
        self.upstream.put_count = 0
        cut = self.wire.arm('/v1/blobs/', 4, method='PUT')
        with self.assertRaises(AttributeError):
            cut.ack_threshold = 3
        cut.skip = 0  # An unrelated countdown change must not open the barrier early.
        for i in (0, 1, 2, 2, 3, 4, 5):
            with closing(http.client.HTTPConnection('127.0.0.1', self.wire.server_port, timeout=5)) as conn:
                conn.request('PUT', '/v1/blobs/' + f'{i:064x}', body=b'ciphertext')
                response = conn.getresponse()
                self.assertEqual(response.status, 429 if i < 2 else 201)
                self.assertEqual(response.getheader('Retry-After'), '1' if i < 2 else None)
                self.assertEqual(response.read(), b'{"error":{"code":"upload_busy"}}' if i < 2 else b'')
            self.assertFalse(cut.blocked.is_set())
            self.assertEqual(cut.ack_threshold, 4)
            self.assertEqual(len(cut.acked), max(0, i - 1))
        outcome = []
        def next_put():
            try:
                self.request('PUT', '/v1/blobs/' + 'f' * 64, b'ciphertext')
                outcome.append('unexpected reply')
            except http.client.RemoteDisconnected:
                outcome.append('disconnected')
        client = threading.Thread(target=next_put)
        client.start()
        try:
            self.assertTrue(cut.blocked.wait(2))
            self.assertTrue(client.is_alive())
            self.assertEqual(self.upstream.put_count, 7, 'held PUT must not reach peer')
            self.assertEqual(len(cut.acked), 4)
            self.assertEqual(self.wire.upload_refusals['upload_busy'], 2)
            row, = self.wire.evidence()
            self.assertEqual(row['statuses'], {'429': 2, '201': 5, 'withheld': 1})
            self.assertEqual(row['retryAfterSeconds'], {'1': 2})
        finally:
            self.wire.disarm()
            client.join(timeout=6)
        self.assertFalse(client.is_alive())
        self.assertEqual(outcome, ['disconnected'])

    def test_setup_pacing_spaces_upstream_requests(self):
        self.wire.min_interval = 0.25
        for method in ('HEAD', 'GET', 'POST'):
            self.assertEqual(self.request(method, '/v1/stats')[0], 200)
        a, b, c = self.upstream.seen_times
        self.assertGreaterEqual(b - a, 0.23)
        self.assertGreaterEqual(c - b, 0.23)

    def test_unapproved_routes_are_not_forwarded(self):
        status, _ = self.request('POST', '/outside', b'secret')
        self.assertEqual(status, 404)


if __name__ == '__main__':
    unittest.main()
