"""Generated-binding GC contract. Uses only disposable public API fixtures.

Run with SSYNC_FIXTURE and PYTHONPATH as in scripts/README.md. The loopback
proxy drops seal replies and reports a plan as expired once, but never extracts
identities from requests or DBs.
"""
import copy
import http.client
import http.server
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import unittest
import urllib.parse

from ssync_ffi import GcInspection, SsyncError, Vault


class GcSnapshotContract(unittest.TestCase):
    def test_durable_scoped_compare_and_act(self):
        with subprocess.Popen([os.environ['SSYNC_FIXTURE'], '--storage'],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as peer:
            try:
                url, token, password, _ = [peer.stdout.readline().strip() for _ in range(4)]
                target = urllib.parse.urlsplit(url)
                state = {'calls': [], 'lose': False, 'expire': False}

                class Proxy(http.server.BaseHTTPRequestHandler):
                    protocol_version = 'HTTP/1.1'

                    def log_message(self, *_):
                        pass

                    def forward(self):
                        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
                        state['calls'].append((self.command, self.path))
                        if (state['expire'] and self.command == 'GET'
                                and self.path.startswith('/v2/gc/plans/')
                                and self.path.count('/') == 4):
                            # The plan route alone reports the plan as gone
                            # (expired or pruned server-side), once; the peer
                            # itself never sees this status request.
                            state['expire'] = False
                            # The peer's own v2 error envelope.
                            response = b'{"error":{"code":"not_found","message":"not found"}}'
                            self.send_response(404)
                            self.send_header('Content-Type', 'application/json')
                            self.send_header('Content-Length', str(len(response)))
                            self.end_headers()
                            self.wfile.write(response)
                            return
                        conn = http.client.HTTPConnection(target.hostname, target.port, timeout=15)
                        try:
                            conn.request(self.command, self.path, body,
                                         {k: v for k, v in self.headers.items()
                                          if k.lower() not in ('host', 'connection')})
                            response = conn.getresponse()
                            data = response.read()
                            if self.path.endswith('/seal') and state['lose']:
                                self.close_connection = True
                                self.connection.shutdown(socket.SHUT_RDWR)
                                self.connection.close()
                                return
                            self.send_response(response.status)
                            for k, v in response.getheaders():
                                if k.lower() not in ('connection', 'transfer-encoding', 'content-length'):
                                    self.send_header(k, v)
                            self.send_header('Content-Length', str(len(data)))
                            self.end_headers()
                            self.wfile.write(data)
                        finally:
                            conn.close()

                    do_GET = do_POST = do_PUT = do_DELETE = forward

                server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Proxy)
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                try:
                    with tempfile.TemporaryDirectory() as root:
                        data, cache = str(Path(root, 'data')), str(Path(root, 'cache'))
                        proxied = f'http://127.0.0.1:{server.server_port}'
                        v = Vault.open(data, cache)
                        v.configure(proxied, token, 'binding-gc')
                        v.unlock_with_password(password)
                        v.sync_now()
                        legacy = Path(data, 'gc-declare.db')
                        legacy.write_bytes(b'opaque legacy unscoped journal')

                        def disk():
                            return {p.name: p.read_bytes() for p in Path(data).glob('gc-declare*')}

                        def rejects(snapshot):
                            before, files = len(state['calls']), disk()
                            with self.assertRaises(SsyncError.Conflict):
                                v.gc_declare_retry_if_current(snapshot)
                            with self.assertRaises(SsyncError.Conflict):
                                v.gc_declare_forget_if_current(snapshot)
                            self.assertEqual(state['calls'][before:], [])
                            self.assertEqual(disk(), files)

                        def status_paths(calls):
                            return [p for m, p in calls if m == 'GET' and p.count('/') == 4]

                        def freeze():
                            # Loses the seal reply after the plan was created and
                            # read once, so the pending journal records the plan.
                            before, state['lose'] = len(state['calls']), True
                            with self.assertRaises(SsyncError.Network):
                                v.gc_declare()
                            state['lose'] = False
                            pending = v.gc_declare_pending()
                            self.assertIsNotNone(pending)
                            self.assertEqual(len(status_paths(state['calls'][before:])), 1)
                            return pending, status_paths(state['calls'][before:])[0]

                        before, files = len(state['calls']), disk()
                        self.assertIsNone(v.gc_declare_pending())
                        self.assertEqual(state['calls'][before:], [])
                        self.assertEqual(disk(), files)
                        pending, _ = freeze()
                        self.assertEqual(len(pending.manifest), 64)
                        self.assertEqual(len(pending.request_id), 32)
                        for field in ('scope', 'generation', 'manifest', 'request_id', 'head'):
                            wrong = copy.copy(pending)
                            setattr(wrong, field, getattr(wrong, field) + (1 if field == 'head' else 'x'))
                            rejects(wrong)

                        v.lock()
                        del v
                        v = Vault.open(data, cache)
                        v.unlock_with_password(password)
                        before, files = len(state['calls']), disk()
                        self.assertEqual(v.gc_declare_pending(), pending)
                        self.assertEqual(state['calls'][before:], [])
                        self.assertEqual(disk(), files)
                        outcome = v.gc_declare_retry_if_current(pending)
                        self.assertIsInstance(outcome, GcInspection.DONE)
                        report = outcome[0]
                        self.assertEqual((report.manifest, report.request_id),
                                         (pending.manifest, pending.request_id))
                        self.assertIsNone(v.gc_declare_pending())
                        rejects(pending)
                        # A completed report settled its journal: discard fails closed.
                        before, files = len(state['calls']), disk()
                        with self.assertRaises(SsyncError.Conflict):
                            v.gc_declare_discard_if_current(pending)
                        self.assertEqual(state['calls'][before:], [])
                        self.assertEqual(disk(), files)

                        pending, _ = freeze()
                        v.configure(url, token, 'replacement')
                        self.assertIsNone(v.gc_declare_pending())
                        rejects(pending)
                        v.configure(proxied, token, 'back-to-A')
                        self.assertIsNone(v.gc_declare_pending())
                        rejects(pending)
                        replacement, _ = freeze()
                        self.assertEqual(replacement.scope, pending.scope)
                        self.assertNotEqual(replacement.generation, pending.generation)
                        rejects(pending)
                        before = len(state['calls'])
                        v.gc_declare_forget_if_current(replacement)
                        self.assertEqual(state['calls'][before:], [])
                        rejects(replacement)

                        def recreates():
                            # A plan the server no longer has is recreated from
                            # the frozen identity: one status, one create, the
                            # same plan and the same displayed pair — never a new
                            # request id. Both public retry entry points.
                            before, state['expire'] = len(state['calls']), True
                            return before

                        def recreated(calls, plan_path):
                            # status (not found) -> one create -> status again,
                            # for the same plan; never a second request id.
                            statuses = status_paths(calls)
                            creates = [p for m, p in calls if m == 'POST' and p == '/v2/gc/plans']
                            self.assertEqual(statuses, [plan_path, plan_path], calls)
                            self.assertEqual(creates, ['/v2/gc/plans'], calls)

                        # Settled before the catalog advances: a stale-head
                        # declaration cannot be retried or forgotten, by design.
                        for retry in (lambda snap: v.gc_declare_retry_if_current(snap),
                                      lambda snap: v.gc_declare_retry(snap.manifest, snap.request_id)):
                            pending, plan_path = freeze()
                            before = recreates()
                            outcome = retry(pending)
                            self.assertIsInstance(outcome, GcInspection.DONE)
                            report = outcome[0]
                            self.assertEqual((report.manifest, report.request_id),
                                             (pending.manifest, pending.request_id))
                            self.assertEqual(report.plan, plan_path.rsplit('/', 1)[1])
                            recreated(state['calls'][before:], plan_path)
                            self.assertIsNone(v.gc_declare_pending())
                            rejects(pending)
                        stale, _ = freeze()
                        v.create_folder('0' * 32, 'advance-after-freeze')
                        rejects(stale)
                        before = len(state['calls'])
                        with self.assertRaises(SsyncError.Conflict):
                            v.gc_declare_retry(stale.manifest, stale.request_id)
                        self.assertEqual(state['calls'][before:], [])
                        # The exact stale-head record is intentionally discardable,
                        # locally only; a second discard is a Conflict.
                        v.gc_declare_discard_if_current(stale)
                        self.assertEqual(state['calls'][before:], [])
                        self.assertIsNone(v.gc_declare_pending())
                        files = disk()
                        with self.assertRaises(SsyncError.Conflict):
                            v.gc_declare_discard_if_current(stale)
                        self.assertEqual(state['calls'][before:], [])
                        self.assertEqual(disk(), files)
                        self.assertEqual(legacy.read_bytes(), b'opaque legacy unscoped journal')
                        v.lock()
                        del v
                finally:
                    server.shutdown()
                    server.server_close()
                    thread.join()
            finally:
                peer.stdin.close()


if __name__ == '__main__':
    unittest.main()
