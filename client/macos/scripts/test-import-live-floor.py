"""Exercise import admission over daemon IPC and a disposable delivery server."""
import base64
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import threading
import time
import unittest

fixture = runpy.run_path(str(Path(__file__).with_name("test-upload-cooldown-real.py")))


class ImportFloor(unittest.TestCase):
    def exercise(self, code):
        with tempfile.TemporaryDirectory() as tmp, self.subTest(code=code):
            port = fixture["free_port"]()
            server = subprocess.Popen([os.environ["SSYNC_SERVER_BIN"], "--listen", f"127.0.0.1:{port}",
                                       "--data-dir", tmp + "/data"], env={**os.environ, "SSYNC_TOKENS": fixture["TOKEN"]})
            self.addCleanup(server.wait, 5)
            self.addCleanup(server.terminate)
            fixture["wait_server"](port, server)
            wire = []
            inject = threading.Event()

            class Proxy(BaseHTTPRequestHandler):
                protocol_version = "HTTP/1.1"

                def exchange(self):
                    body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    wire.append((self.command, self.path.split("?")[0]))
                    headers = {}
                    if inject.is_set() and self.command in ("PUT", "POST") and "/blob" in self.path:
                        inject.clear()
                        status = 429
                        body = json.dumps({"error": {"code": code, "message": code}}).encode()
                        headers = {"Content-Type": "application/json", "Retry-After": "3"}
                    else:
                        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                        try:
                            conn.request(self.command, self.path, body, dict(self.headers))
                            resp = conn.getresponse()
                            status, headers, body = resp.status, dict(resp.getheaders()), resp.read()
                        finally:
                            conn.close()
                    self.send_response(status)
                    for k, v in headers.items():
                        if k.lower() not in ("content-length", "transfer-encoding", "connection"):
                            self.send_header(k, v)
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Connection", "close")
                    self.close_connection = True
                    self.end_headers()
                    self.wfile.write(body)

                do_GET = do_POST = do_PUT = do_HEAD = exchange

                def log_message(self, *args):
                    pass

            proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            self.addCleanup(proxy.server_close)
            self.addCleanup(proxy.shutdown)
            state = Path(tmp, "state")
            state.mkdir(mode=0o700)
            daemon = fixture["DaemonClient"](os.environ["SSYNC_DAEMON_BIN"], str(state))
            self.addCleanup(daemon.proc.stdout.close)
            self.addCleanup(daemon.proc.stderr.close)
            self.addCleanup(daemon.close)
            rpc = daemon.call
            init = rpc("init_vault", dict(url=f"http://127.0.0.1:{proxy.server_port}",
                token=fixture["TOKEN"], device_name="floor", password="isolated-test-password"))
            self.assertTrue(init["ok"], (init, wire))
            source = Path(tmp, "sample.bin")
            data = bytes(range(256)) * 100
            source.write_bytes(data)
            params = dict(local_path=str(source), remote_dir="/", jobs=1, thumbnails=False)
            wire.clear()
            inject.set()
            first = rpc("import_folder", params)
            self.assertFalse(inject.is_set(), wire)
            self.assertEqual((first["error"]["code"], first["error"]["retry_after_ms"]), (code, 3000))
            before = list(wire)
            local = rpc("import_folder", params)["error"]
            self.assertEqual(wire, before)
            self.assertEqual(local["code"], code)
            self.assertTrue(0 < local["retry_after_ms"] <= 3000)
            time.sleep(local["retry_after_ms"] / 1000 + .05)
            recovered = rpc("import_folder", params)
            self.assertEqual(recovered["result"]["imported_files"], 1)
            posts = [path for method, path in wire if method == "POST" and "/log" in path]
            self.assertEqual(len(posts), 1, wire)
            items = rpc("list_children", {"parent_id": ""})["result"]["items"]
            self.assertEqual([i["name"] for i in items], [source.name])
            read = rpc("read_file_range", dict(id=items[0]["id"], offset=0, length=len(data)))["result"]
            self.assertEqual(base64.b64decode(read["data_b64"]), data)
            print(code, "wire_ms=3000 local_ms=", local["retry_after_ms"], "extra_wire=0 log_posts=1 sha256=", hashlib.sha256(data).hexdigest())

    def test_rate_limited(self):
        self.exercise("rate_limited")

    def test_upload_busy(self):
        self.exercise("upload_busy")


if __name__ == "__main__":
    unittest.main()
