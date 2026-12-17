#!/usr/bin/env python3
"""Focused unit regressions for deploy/test-offline.py readiness helpers.

Verifies that printing 'listening on ...' before a post-bind startup failure
(such as control.sock EINVAL) is never treated as ready, that startup stderr is
captured, and that readiness waits are bounded and require authenticated HTTP.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest


def _load_test_offline():
    path = Path(__file__).resolve().parent / 'test-offline.py'
    spec = importlib.util.spec_from_file_location('test_offline', path)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


OFFLINE = _load_test_offline()


class ReadinessRegressionTests(unittest.TestCase):
    def _spawn(self, code, tmp_dir, stem):
        out_path = tmp_dir / f'{stem}.out'
        err_path = tmp_dir / f'{stem}.err'
        with out_path.open('wb') as out_f, err_path.open('wb') as err_f:
            proc = subprocess.Popen([sys.executable, '-u', '-c', code], stdout=out_f, stderr=err_f)
        return proc, out_path, err_path

    def test_native_early_exit_after_banner_fails_fast_with_stderr(self):
        with tempfile.TemporaryDirectory(prefix='ssync-ready-reg-') as td:
            tmp = Path(td)
            proc, out_p, err_p = self._spawn(
                'import sys\n'
                'print("listening on 127.0.0.1:1", flush=True)\n'
                'print("Error: cannot bind control socket\\nCaused by:\\n    Invalid argument (os error 22)", '
                'file=sys.stderr, flush=True)\n'
                'sys.exit(1)\n',
                tmp, 'native_early')
            try:
                t0 = time.monotonic()
                with self.assertRaises(OFFLINE.StartupError) as ctx:
                    OFFLINE.wait_for_native_ready(proc, out_p, err_p, 'tok', timeout=5.0)
                elapsed = time.monotonic() - t0
                msg = str(ctx.exception)
                self.assertLess(elapsed, 3.0)
                self.assertIn('exited early', msg)
                self.assertIn('rc=1', msg)
                self.assertIn('cannot bind control socket', msg)
                self.assertIn('Invalid argument (os error 22)', msg)
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=5)

    def test_container_early_exit_after_banner_fails_fast_with_stderr(self):
        with tempfile.TemporaryDirectory(prefix='ssync-ready-reg-') as td:
            tmp = Path(td)
            proc, out_p, err_p = self._spawn(
                'import sys, time\n'
                'print("listening on 0.0.0.0:8787", flush=True)\n'
                'time.sleep(0.05)\n'
                'print("Error: cannot bind control socket: Invalid argument (os error 22)", '
                'file=sys.stderr, flush=True)\n'
                'sys.exit(1)\n',
                tmp, 'container_early')
            try:
                t0 = time.monotonic()
                with self.assertRaises(OFFLINE.StartupError) as ctx:
                    OFFLINE.wait_for_container_ready(
                        proc, 'fake-container', out_p, err_p, 'tok', {}, timeout=5.0,
                        probe_fn=lambda name, tok, env, timeout=1.0: (False, 'Error response from daemon: No such container'))
                elapsed = time.monotonic() - t0
                msg = str(ctx.exception)
                self.assertLess(elapsed, 3.0)
                self.assertIn('exited early', msg)
                self.assertIn('rc=1', msg)
                self.assertIn('cannot bind control socket', msg)
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=5)

    def test_container_timeout_when_probe_never_passes(self):
        with tempfile.TemporaryDirectory(prefix='ssync-ready-reg-') as td:
            tmp = Path(td)
            proc, out_p, err_p = self._spawn(
                'import time\n'
                'print("listening on 0.0.0.0:8787", flush=True)\n'
                'time.sleep(30)\n',
                tmp, 'container_hang')
            try:
                t0 = time.monotonic()
                with self.assertRaises(OFFLINE.StartupError) as ctx:
                    OFFLINE.wait_for_container_ready(
                        proc, 'stuck-container', out_p, err_p, 'tok', {}, timeout=0.4,
                        probe_fn=lambda name, tok, env, timeout=1.0: (False, 'curl: (7) Failed to connect'))
                elapsed = time.monotonic() - t0
                msg = str(ctx.exception)
                self.assertLess(elapsed, 3.0)
                self.assertIn('not ready within', msg)
                self.assertIn('Failed to connect', msg)
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=5)

    def test_native_readiness_requires_authenticated_stats(self):
        expected_token = 'secret-token-value'

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                pass

            def do_GET(self):
                if self.path == '/v1/health':
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b'{"status":"ok"}')
                elif self.path == '/v1/stats':
                    if self.headers.get('Authorization') == 'Bearer ' + expected_token:
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(b'{"protocol":1}')
                    else:
                        self.send_response(401)
                        self.end_headers()
                        self.wfile.write(b'unauthorized')
                else:
                    self.send_response(404)
                    self.end_headers()

        srv = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        addr = f'127.0.0.1:{srv.server_address[1]}'
        thread = threading.Thread(target=srv.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory(prefix='ssync-ready-reg-') as td:
                tmp = Path(td)
                proc, out_p, err_p = self._spawn(
                    f'import time\nprint("listening on {addr}", flush=True)\ntime.sleep(30)\n',
                    tmp, 'native_auth')
                try:
                    with self.assertRaises(OFFLINE.StartupError) as ctx:
                        OFFLINE.wait_for_native_ready(proc, out_p, err_p, 'wrong-token', timeout=0.3)
                    self.assertIn('/v1/stats returned 401', str(ctx.exception))

                    got = OFFLINE.wait_for_native_ready(proc, out_p, err_p, expected_token, timeout=5.0)
                    self.assertEqual(got, addr)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                    proc.wait(timeout=5)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_holder_early_exit_captures_stderr(self):
        with tempfile.TemporaryDirectory(prefix='ssync-ready-reg-') as td:
            tmp = Path(td)
            proc, out_p, err_p = self._spawn(
                'import sys\nprint("flock: /data/LOCK: No such file", file=sys.stderr, flush=True)\nsys.exit(1)\n',
                tmp, 'holder_early')
            try:
                with self.assertRaises(OFFLINE.StartupError) as ctx:
                    OFFLINE.wait_for_holder_ready(proc, out_p, err_p, timeout=5.0)
                msg = str(ctx.exception)
                self.assertIn('exited early', msg)
                self.assertIn('flock: /data/LOCK', msg)
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=5)


if __name__ == '__main__':
    unittest.main(verbosity=2)
